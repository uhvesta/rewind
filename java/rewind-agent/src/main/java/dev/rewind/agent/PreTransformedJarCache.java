package dev.rewind.agent;

import java.io.BufferedOutputStream;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.AtomicMoveNotSupportedException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.nio.file.StandardCopyOption;
import java.security.MessageDigest;
import java.security.NoSuchAlgorithmException;
import java.util.Enumeration;
import java.util.Map;
import java.util.Objects;
import java.util.TreeMap;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.atomic.AtomicLong;
import java.util.jar.JarEntry;
import java.util.jar.JarFile;
import java.util.jar.JarOutputStream;
import java.util.zip.ZipEntry;

/**
 * Deterministic whole-JAR pre-transformation cache keyed by SHA-256 of
 * (source JAR bytes + agentVersion + transformFlags).
 *
 * <p>Every cached jar carries {@link #INDEX_ENTRY}: one line per transformed class entry with the
 * SHA-256 of the source bytes it was generated from and its entry path (including
 * {@code META-INF/versions/N/} paths). {@link #lookupClass} returns cached bytes only for an entry
 * whose source digest equals the digest of the bytes the JVM actually handed to the transformer, so
 * a class rewritten by a preceding agent, or a multi-release variant other than the one the cache
 * entry was generated from, is a miss and gets transformed from its real bytes.
 */
public final class PreTransformedJarCache {

    public interface ClassTransformFn {
        byte[] transform(String internalClassName, byte[] rawClassBytes);
    }

    static final String INDEX_ENTRY = "META-INF/rewind-jarcache/source-digests.txt";
    private static final String FORMAT_TAG = "jarcache-v2-source-digest-index";
    private static final ConcurrentHashMap<String, Map<String, String>> INDEXES = new ConcurrentHashMap<>();

    private static final char[] HEX_CHARS = "0123456789abcdef".toCharArray();
    private static final int IO_BUF_SIZE = 8192;

    private static final AtomicLong HITS = new AtomicLong(0L);
    private static final AtomicLong MISSES = new AtomicLong(0L);

    private static final ConcurrentHashMap<JarLookupMemoKey, String> JAR_KEY_CACHE = new ConcurrentHashMap<>();
    private static final ConcurrentHashMap<String, JarFile> OPEN_JARS = new ConcurrentHashMap<>();

    private static final ThreadLocal<MessageDigest> SHA256 = ThreadLocal.withInitial(() -> {
        try {
            return MessageDigest.getInstance("SHA-256");
        } catch (NoSuchAlgorithmException e) {
            throw new IllegalStateException("SHA-256 unavailable", e);
        }
    });

    private static final class JarLookupMemoKey {
        final String canonicalJarPath;
        final long size;
        final long mtime;
        final String agentVersion;
        final String transformFlags;

        JarLookupMemoKey(
                String canonicalJarPath,
                long size,
                long mtime,
                String agentVersion,
                String transformFlags
        ) {
            this.canonicalJarPath = canonicalJarPath;
            this.size = size;
            this.mtime = mtime;
            this.agentVersion = agentVersion == null ? "" : agentVersion;
            this.transformFlags = transformFlags == null ? "" : transformFlags;
        }

        @Override
        public boolean equals(Object o) {
            if (this == o) {
                return true;
            }
            if (!(o instanceof JarLookupMemoKey)) {
                return false;
            }
            JarLookupMemoKey other = (JarLookupMemoKey) o;
            return size == other.size
                    && mtime == other.mtime
                    && Objects.equals(canonicalJarPath, other.canonicalJarPath)
                    && Objects.equals(agentVersion, other.agentVersion)
                    && Objects.equals(transformFlags, other.transformFlags);
        }

        @Override
        public int hashCode() {
            return Objects.hash(
                    canonicalJarPath,
                    Long.valueOf(size),
                    Long.valueOf(mtime),
                    agentVersion,
                    transformFlags
            );
        }
    }

    private PreTransformedJarCache() {
    }

    public static boolean isEnabled() {
        return !isBlank(System.getProperty("rewind.jarCacheDir"))
                || !isBlank(System.getenv("REWIND_JAR_CACHE_DIR"));
    }

    public static Path resolveCacheDir() {
        String prop = System.getProperty("rewind.jarCacheDir");
        if (!isBlank(prop)) {
            return Paths.get(prop.trim());
        }
        String env = System.getenv("REWIND_JAR_CACHE_DIR");
        if (!isBlank(env)) {
            return Paths.get(env.trim());
        }
        String rewindHome = System.getenv("REWIND_HOME");
        if (!isBlank(rewindHome)) {
            return Paths.get(rewindHome.trim(), "cache", "jars");
        }
        return Paths.get(System.getProperty("user.home", "."), ".rewind", "cache", "jars");
    }

    public static String computeJarKey(byte[] jarBytes, String agentVersion, String transformFlags) {
        MessageDigest md = SHA256.get();
        md.reset();
        if (jarBytes != null && jarBytes.length > 0) {
            md.update(jarBytes);
        }
        finishDigest(md, agentVersion, transformFlags);
        return toLowerHex(md.digest());
    }

    public static String computeJarKey(Path jarPath, String agentVersion, String transformFlags) throws IOException {
        if (jarPath == null) {
            throw new IOException("jarPath is null");
        }
        MessageDigest md = SHA256.get();
        md.reset();
        byte[] buf = new byte[IO_BUF_SIZE];
        try (InputStream in = Files.newInputStream(jarPath)) {
            int n;
            while ((n = in.read(buf)) >= 0) {
                if (n > 0) {
                    md.update(buf, 0, n);
                }
            }
        }
        finishDigest(md, agentVersion, transformFlags);
        return toLowerHex(md.digest());
    }

    public static Path getCachedJarPath(Path cacheDir, String key) {
        Path base = cacheDir != null ? cacheDir : resolveCacheDir();
        return base.resolve(key + ".jar");
    }

    public static Path preTransformJar(
            Path sourceJar,
            Path cacheDir,
            String agentVersion,
            String transformFlags,
            ClassTransformFn transformer
    ) throws IOException {
        if (sourceJar == null) {
            throw new IOException("sourceJar is null");
        }
        Path targetDir = cacheDir != null ? cacheDir : resolveCacheDir();
        String key = computeJarKey(sourceJar, agentVersion, transformFlags);
        Path target = getCachedJarPath(targetDir, key);
        if (Files.isRegularFile(target) && Files.isReadable(target) && Files.size(target) > 0L) {
            HITS.incrementAndGet();
            return target;
        }

        MISSES.incrementAndGet();
        Files.createDirectories(targetDir);

        TreeMap<String, byte[]> sortedEntries = new TreeMap<>();
        TreeMap<String, String> sourceDigests = new TreeMap<>();
        byte[] buf = new byte[IO_BUF_SIZE];
        try (JarFile jf = new JarFile(sourceJar.toFile())) {
            Enumeration<JarEntry> entries = jf.entries();
            while (entries.hasMoreElements()) {
                JarEntry entry = entries.nextElement();
                if (entry.isDirectory()) {
                    continue;
                }
                String name = entry.getName();
                byte[] rawBytes = readEntryBytes(jf, entry, buf);
                if (isTransformableClassEntry(name) && transformer != null) {
                    String internalName = extractInternalClassName(name);
                    byte[] transformed = transformer.transform(internalName, rawBytes);
                    sortedEntries.put(name, transformed != null ? transformed : rawBytes);
                    sourceDigests.put(name, sha256Hex(rawBytes));
                } else {
                    sortedEntries.put(name, rawBytes);
                }
            }
        }
        StringBuilder index = new StringBuilder();
        for (Map.Entry<String, String> e : sourceDigests.entrySet()) {
            index.append(e.getValue()).append(' ').append(e.getKey()).append('\n');
        }
        sortedEntries.put(INDEX_ENTRY, index.toString().getBytes(StandardCharsets.UTF_8));

        Path tempFile = Files.createTempFile(targetDir, "jarcache-", ".jar.tmp");
        try {
            try (JarOutputStream out = new JarOutputStream(
                    new BufferedOutputStream(Files.newOutputStream(tempFile)))) {
                for (Map.Entry<String, byte[]> entry : sortedEntries.entrySet()) {
                    JarEntry je = new JarEntry(entry.getKey());
                    je.setTime(0L);
                    out.putNextEntry(je);
                    byte[] data = entry.getValue();
                    if (data.length > 0) {
                        out.write(data);
                    }
                    out.closeEntry();
                }
            }
            try {
                Files.move(tempFile, target, StandardCopyOption.ATOMIC_MOVE, StandardCopyOption.REPLACE_EXISTING);
            } catch (AtomicMoveNotSupportedException ignored) {
                Files.move(tempFile, target, StandardCopyOption.REPLACE_EXISTING);
            }
        } finally {
            Files.deleteIfExists(tempFile);
        }
        return target;
    }

    /**
     * Returns the cached transformation of {@code incomingClassBytes}, or null. A hit requires that
     * the cached jar recorded an entry for this class generated from byte-identical source bytes.
     */
    public static byte[] lookupClass(
            Path sourceJar,
            String internalClassName,
            String agentVersion,
            String transformFlags,
            byte[] incomingClassBytes
    ) {
        if (sourceJar == null || isBlank(internalClassName) || incomingClassBytes == null) {
            MISSES.incrementAndGet();
            return null;
        }
        try {
            if (!Files.isRegularFile(sourceJar) || !Files.isReadable(sourceJar)) {
                MISSES.incrementAndGet();
                return null;
            }
            String canonical = canonicalize(sourceJar);
            long size = Files.size(sourceJar);
            long mtime = Files.getLastModifiedTime(sourceJar).toMillis();
            JarLookupMemoKey memoKey = new JarLookupMemoKey(canonical, size, mtime, agentVersion, transformFlags);
            String jarKey = JAR_KEY_CACHE.get(memoKey);
            if (jarKey == null) {
                jarKey = computeJarKey(sourceJar, agentVersion, transformFlags);
                JAR_KEY_CACHE.putIfAbsent(memoKey, jarKey);
            }
            Path cachedJar = getCachedJarPath(resolveCacheDir(), jarKey);
            if (!Files.isRegularFile(cachedJar) || !Files.isReadable(cachedJar)) {
                MISSES.incrementAndGet();
                return null;
            }
            String cachedKey = canonicalize(cachedJar);
            JarFile jf = getOrOpenJarFile(cachedKey, cachedJar);
            if (jf == null) {
                MISSES.incrementAndGet();
                return null;
            }
            String normClass = internalClassName.indexOf('.') >= 0
                    ? internalClassName.replace('.', '/')
                    : internalClassName;
            String entryName = sourceIndex(cachedKey, jf).get(sha256Hex(incomingClassBytes) + ' ' + normClass);
            if (entryName == null) {
                MISSES.incrementAndGet();
                return null;
            }
            ZipEntry entry = jf.getEntry(entryName);
            if (entry == null || entry.isDirectory()) {
                MISSES.incrementAndGet();
                return null;
            }
            byte[] bytes = readEntryBytes(jf, entry, new byte[IO_BUF_SIZE]);
            HITS.incrementAndGet();
            return bytes;
        } catch (IOException | RuntimeException ignored) {
            MISSES.incrementAndGet();
            return null;
        }
    }

    public static long getHits() {
        return HITS.get();
    }

    public static long getMisses() {
        return MISSES.get();
    }

    public static void resetForTests() {
        JAR_KEY_CACHE.clear();
        INDEXES.clear();
        for (Map.Entry<String, JarFile> e : OPEN_JARS.entrySet()) {
            JarFile jf = e.getValue();
            if (jf != null) {
                try {
                    jf.close();
                } catch (IOException ignored) {
                }
            }
        }
        OPEN_JARS.clear();
        HITS.set(0L);
        MISSES.set(0L);
    }

    private static JarFile getOrOpenJarFile(String cachedKey, Path cachedJar) {
        JarFile existing = OPEN_JARS.get(cachedKey);
        if (existing != null) {
            return existing;
        }
        try {
            JarFile opened = new JarFile(cachedJar.toFile());
            JarFile prev = OPEN_JARS.putIfAbsent(cachedKey, opened);
            if (prev != null) {
                try {
                    opened.close();
                } catch (IOException ignored) {
                }
                return prev;
            }
            return opened;
        } catch (IOException ignored) {
            return null;
        }
    }

    /** "sourceDigest internalName" -> entry path; empty (all misses) for jars without an index. */
    private static Map<String, String> sourceIndex(String cachedKey, JarFile jf) throws IOException {
        Map<String, String> existing = INDEXES.get(cachedKey);
        if (existing != null) {
            return existing;
        }
        Map<String, String> index = new java.util.HashMap<>();
        ZipEntry indexEntry = jf.getEntry(INDEX_ENTRY);
        if (indexEntry != null) {
            String text = new String(readEntryBytes(jf, indexEntry, new byte[IO_BUF_SIZE]), StandardCharsets.UTF_8);
            for (String line : text.split("\n")) {
                int sp = line.indexOf(' ');
                if (sp <= 0) {
                    continue;
                }
                String entryName = line.substring(sp + 1);
                if (!isTransformableClassEntry(entryName)) {
                    continue;
                }
                String key = line.substring(0, sp) + ' ' + extractInternalClassName(entryName);
                if (!index.containsKey(key)) {
                    index.put(key, entryName);
                }
            }
        }
        Map<String, String> prev = INDEXES.putIfAbsent(cachedKey, index);
        return prev != null ? prev : index;
    }

    private static String sha256Hex(byte[] bytes) {
        MessageDigest md = SHA256.get();
        md.reset();
        return toLowerHex(md.digest(bytes));
    }

    private static void finishDigest(MessageDigest md, String agentVersion, String transformFlags) {
        md.update((byte) 0);
        md.update(FORMAT_TAG.getBytes(StandardCharsets.UTF_8));
        md.update((byte) 0);
        if (agentVersion != null && !agentVersion.isEmpty()) {
            md.update(agentVersion.getBytes(StandardCharsets.UTF_8));
        }
        md.update((byte) 0);
        if (transformFlags != null && !transformFlags.isEmpty()) {
            md.update(transformFlags.getBytes(StandardCharsets.UTF_8));
        }
    }

    private static byte[] readEntryBytes(JarFile jf, ZipEntry entry, byte[] buf) throws IOException {
        long size = entry.getSize();
        int initialCap = (size > 0L && size < Integer.MAX_VALUE) ? (int) size : 1024;
        ByteArrayOutputStream baos = new ByteArrayOutputStream(initialCap);
        try (InputStream in = jf.getInputStream(entry)) {
            int n;
            while ((n = in.read(buf)) >= 0) {
                if (n > 0) {
                    baos.write(buf, 0, n);
                }
            }
        }
        return baos.toByteArray();
    }

    private static boolean isTransformableClassEntry(String entryName) {
        if (entryName == null || !entryName.endsWith(".class")) {
            return false;
        }
        return !"module-info.class".equals(entryName) && !entryName.endsWith("/module-info.class");
    }

    private static String extractInternalClassName(String entryName) {
        String trimmed = entryName;
        if (trimmed.startsWith("META-INF/versions/")) {
            int verStart = "META-INF/versions/".length();
            int slash = trimmed.indexOf('/', verStart);
            if (slash > verStart) {
                trimmed = trimmed.substring(slash + 1);
            }
        }
        return trimmed.substring(0, trimmed.length() - ".class".length());
    }

    private static String toLowerHex(byte[] bytes) {
        char[] chars = new char[bytes.length * 2];
        for (int i = 0; i < bytes.length; i++) {
            int b = bytes[i] & 0xFF;
            chars[i * 2] = HEX_CHARS[b >>> 4];
            chars[i * 2 + 1] = HEX_CHARS[b & 0x0F];
        }
        return new String(chars);
    }

    private static String canonicalize(Path path) {
        try {
            return path.toRealPath().normalize().toString();
        } catch (IOException ignored) {
            return path.toAbsolutePath().normalize().toString();
        }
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
}
