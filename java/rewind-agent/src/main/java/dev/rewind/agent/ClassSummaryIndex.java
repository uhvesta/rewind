package dev.rewind.agent;

import dev.rewind.rt.RewindHooks;

import java.io.BufferedInputStream;
import java.io.BufferedOutputStream;
import java.io.DataInputStream;
import java.io.DataOutputStream;
import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.AtomicMoveNotSupportedException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.nio.file.StandardCopyOption;
import java.util.Arrays;
import java.util.Collections;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Objects;
import java.util.Set;

/**
 * Binary whole-classpath summary index (.rewind/class-summary-v1.bin) loaded by the agent
 * to query method purity/effect flags and effectively-final fields in O(1).
 */
public final class ClassSummaryIndex {

    public static final byte[] MAGIC = new byte[] {'R', 'W', 'C', 'S', 'U', 'M', '0', '1'};
    public static final int VERSION = 1;

    public static final int FLAG_READS_SHARED = 0x0001;
    public static final int FLAG_WRITES_SHARED = 0x0002;
    public static final int FLAG_HAS_SYNC = 0x0004;
    public static final int FLAG_HAS_ENV_OR_CLOCK = 0x0008;
    public static final int FLAG_HAS_YIELD_FREE_LOOP = 0x0010;
    public static final int FLAG_RETURNS_FRESH = 0x0020;
    public static final int FLAG_ARG_ESCAPE_MASK = 0x3FC0;
    public static final int FLAG_IS_EFFECTIVELY_FINAL_CLASS = 0x4000;
    public static final int EFFECT_FLAGS_MASK = FLAG_READS_SHARED
            | FLAG_WRITES_SHARED
            | FLAG_HAS_SYNC
            | FLAG_HAS_ENV_OR_CLOCK
            | FLAG_HAS_YIELD_FREE_LOOP;

    public static final int EF_STATIC_CLINIT_ONLY = 0x01;
    public static final int EF_INSTANCE_INIT_ONLY_THIS_UNESCAPED = 0x02;

    private static final int FINGERPRINT_LEN = 32;
    private static final int MAX_ENTRY_COUNT = 10_000_000;
    private static final char[] HEX_CHARS = "0123456789abcdef".toCharArray();

    private static final ClassSummaryIndex EMPTY = new ClassSummaryIndex(
            true,
            new byte[FINGERPRINT_LEN],
            Collections.<String>emptySet(),
            Collections.<String, Map<String, Integer>>emptyMap(),
            Collections.<String, Map<String, Integer>>emptyMap(),
            0,
            0
    );

    private static final Object CACHE_LOCK = new Object();
    private static volatile CachedSummary cachedCurrent;

    public static final class MethodSummaryEntry {
        public final String className;
        public final String methodName;
        public final String desc;
        public final int flags;

        public MethodSummaryEntry(String className, String methodName, String desc, int flags) {
            this.className = normalizeClassName(className);
            this.methodName = methodName == null ? "" : methodName;
            this.desc = desc == null ? "" : desc;
            this.flags = flags & 0xFFFF;
        }

        @Override
        public boolean equals(Object o) {
            if (this == o) {
                return true;
            }
            if (!(o instanceof MethodSummaryEntry)) {
                return false;
            }
            MethodSummaryEntry other = (MethodSummaryEntry) o;
            return flags == other.flags
                    && Objects.equals(className, other.className)
                    && Objects.equals(methodName, other.methodName)
                    && Objects.equals(desc, other.desc);
        }

        @Override
        public int hashCode() {
            return Objects.hash(className, methodName, desc, Integer.valueOf(flags));
        }

        @Override
        public String toString() {
            return "MethodSummaryEntry{" + className + "." + methodName + desc + ", flags=0x"
                    + Integer.toHexString(flags) + "}";
        }
    }

    public static final class EffectivelyFinalFieldEntry {
        public final String owner;
        public final String name;
        public final String desc;
        public final int efFlags;

        public EffectivelyFinalFieldEntry(String owner, String name, String desc, int efFlags) {
            this.owner = normalizeClassName(owner);
            this.name = name == null ? "" : name;
            this.desc = desc == null ? "" : desc;
            this.efFlags = efFlags & 0xFF;
        }

        @Override
        public boolean equals(Object o) {
            if (this == o) {
                return true;
            }
            if (!(o instanceof EffectivelyFinalFieldEntry)) {
                return false;
            }
            EffectivelyFinalFieldEntry other = (EffectivelyFinalFieldEntry) o;
            return efFlags == other.efFlags
                    && Objects.equals(owner, other.owner)
                    && Objects.equals(name, other.name)
                    && Objects.equals(desc, other.desc);
        }

        @Override
        public int hashCode() {
            return Objects.hash(owner, name, desc, Integer.valueOf(efFlags));
        }

        @Override
        public String toString() {
            return "EffectivelyFinalFieldEntry{" + owner + "." + name + ":" + desc
                    + ", efFlags=0x" + Integer.toHexString(efFlags) + "}";
        }
    }

    private static final class CachedSummary {
        final String canonicalPath;
        final long lastModifiedMillis;
        final long fileSize;
        final ClassSummaryIndex index;

        CachedSummary(String canonicalPath, long lastModifiedMillis, long fileSize, ClassSummaryIndex index) {
            this.canonicalPath = canonicalPath;
            this.lastModifiedMillis = lastModifiedMillis;
            this.fileSize = fileSize;
            this.index = index;
        }
    }

    private final boolean emptyInstance;
    private final byte[] classpathFingerprint;
    private final Set<String> knownClasses;
    private final Map<String, Map<String, Integer>> methodFlagsByClass;
    private final Map<String, Map<String, Integer>> efFlagsByOwner;
    private final int methodEntryCount;
    private final int efEntryCount;

    private ClassSummaryIndex(
            boolean emptyInstance,
            byte[] classpathFingerprint,
            Set<String> knownClasses,
            Map<String, Map<String, Integer>> methodFlagsByClass,
            Map<String, Map<String, Integer>> efFlagsByOwner,
            int methodEntryCount,
            int efEntryCount
    ) {
        this.emptyInstance = emptyInstance;
        this.classpathFingerprint = classpathFingerprint;
        this.knownClasses = knownClasses;
        this.methodFlagsByClass = methodFlagsByClass;
        this.efFlagsByOwner = efFlagsByOwner;
        this.methodEntryCount = methodEntryCount;
        this.efEntryCount = efEntryCount;
    }

    public static ClassSummaryIndex empty() {
        return EMPTY;
    }

    public static ClassSummaryIndex load(Path path) throws IOException {
        if (path == null) {
            throw new IOException("ClassSummaryIndex path is null");
        }
        try (DataInputStream in = new DataInputStream(new BufferedInputStream(Files.newInputStream(path)))) {
            byte[] magic = new byte[MAGIC.length];
            in.readFully(magic);
            if (!Arrays.equals(magic, MAGIC)) {
                throw new IOException("Invalid ClassSummaryIndex magic header in " + path);
            }
            int version = in.readInt();
            if (version != VERSION) {
                throw new IOException("Unsupported ClassSummaryIndex version: " + version);
            }
            byte[] fp = new byte[FINGERPRINT_LEN];
            in.readFully(fp);

            int methodCount = in.readInt();
            if (methodCount < 0 || methodCount > MAX_ENTRY_COUNT) {
                throw new IOException("Invalid ClassSummaryIndex methodCount: " + methodCount);
            }
            Set<String> classes = new HashSet<>();
            Map<String, Map<String, Integer>> methodMap = new HashMap<>();
            for (int i = 0; i < methodCount; i++) {
                String className = normalizeClassName(readU16String(in));
                String methodName = readU16String(in);
                String desc = readU16String(in);
                int flags = in.readUnsignedShort();
                classes.add(className);
                Map<String, Integer> perClass = methodMap.get(className);
                if (perClass == null) {
                    perClass = new HashMap<>();
                    methodMap.put(className, perClass);
                }
                perClass.put(methodName + desc, Integer.valueOf(flags));
            }

            int efCount = in.readInt();
            if (efCount < 0 || efCount > MAX_ENTRY_COUNT) {
                throw new IOException("Invalid ClassSummaryIndex effectivelyFinalFieldCount: " + efCount);
            }
            Map<String, Map<String, Integer>> efMap = new HashMap<>();
            for (int i = 0; i < efCount; i++) {
                String owner = normalizeClassName(readU16String(in));
                String name = readU16String(in);
                // Descriptor is stored in the binary format for schema completeness.
                readU16String(in);
                int efFlags = in.readUnsignedByte();
                classes.add(owner);
                Map<String, Integer> perOwner = efMap.get(owner);
                if (perOwner == null) {
                    perOwner = new HashMap<>();
                    efMap.put(owner, perOwner);
                }
                perOwner.put(name, Integer.valueOf(efFlags));
            }

            return new ClassSummaryIndex(
                    false,
                    fp,
                    Collections.unmodifiableSet(classes),
                    freezeNestedMap(methodMap),
                    freezeNestedMap(efMap),
                    methodCount,
                    efCount
            );
        }
    }

    public static void write(
            Path path,
            byte[] classpathFingerprint32,
            List<MethodSummaryEntry> methods,
            List<EffectivelyFinalFieldEntry> efFields
    ) throws IOException {
        if (path == null) {
            throw new IOException("Output path is null");
        }
        Path parent = path.toAbsolutePath().normalize().getParent();
        if (parent != null) {
            Files.createDirectories(parent);
        }
        byte[] fp = new byte[FINGERPRINT_LEN];
        if (classpathFingerprint32 != null) {
            System.arraycopy(classpathFingerprint32, 0, fp, 0, Math.min(classpathFingerprint32.length, FINGERPRINT_LEN));
        }
        List<MethodSummaryEntry> safeMethods = methods == null
                ? Collections.<MethodSummaryEntry>emptyList()
                : methods;
        List<EffectivelyFinalFieldEntry> safeEfFields = efFields == null
                ? Collections.<EffectivelyFinalFieldEntry>emptyList()
                : efFields;

        Path tempFile = parent != null
                ? Files.createTempFile(parent, "class-summary-", ".bin.tmp")
                : Files.createTempFile("class-summary-", ".bin.tmp");
        try {
            try (DataOutputStream out = new DataOutputStream(new BufferedOutputStream(Files.newOutputStream(tempFile)))) {
                out.write(MAGIC);
                out.writeInt(VERSION);
                out.write(fp);
                out.writeInt(safeMethods.size());
                for (MethodSummaryEntry entry : safeMethods) {
                    writeU16String(out, entry != null ? entry.className : "");
                    writeU16String(out, entry != null ? entry.methodName : "");
                    writeU16String(out, entry != null ? entry.desc : "");
                    out.writeShort((entry != null ? entry.flags : 0) & 0xFFFF);
                }
                out.writeInt(safeEfFields.size());
                for (EffectivelyFinalFieldEntry entry : safeEfFields) {
                    writeU16String(out, entry != null ? entry.owner : "");
                    writeU16String(out, entry != null ? entry.name : "");
                    writeU16String(out, entry != null ? entry.desc : "");
                    out.writeByte((entry != null ? entry.efFlags : 0) & 0xFF);
                }
            }
            try {
                Files.move(tempFile, path, StandardCopyOption.ATOMIC_MOVE, StandardCopyOption.REPLACE_EXISTING);
            } catch (AtomicMoveNotSupportedException ignored) {
                Files.move(tempFile, path, StandardCopyOption.REPLACE_EXISTING);
            }
        } finally {
            Files.deleteIfExists(tempFile);
        }
    }

    public static ClassSummaryIndex loadCurrent() {
        String configured = firstNonBlank(
                System.getProperty("rewind.classSummaryFile"),
                RewindAgent.getAgentClassSummaryArg(),
                System.getenv("REWIND_CLASS_SUMMARY_FILE")
        );
        if (configured == null) {
            return EMPTY;
        }
        try {
            Path path = Paths.get(configured);
            if (!Files.isRegularFile(path) || !Files.isReadable(path)) {
                return EMPTY;
            }
            String canonicalPath = canonicalize(path);
            long mtime = Files.getLastModifiedTime(path).toMillis();
            long size = Files.size(path);

            CachedSummary cur = cachedCurrent;
            if (cur != null
                    && canonicalPath.equals(cur.canonicalPath)
                    && mtime == cur.lastModifiedMillis
                    && size == cur.fileSize) {
                return cur.index;
            }

            synchronized (CACHE_LOCK) {
                cur = cachedCurrent;
                if (cur != null
                        && canonicalPath.equals(cur.canonicalPath)
                        && mtime == cur.lastModifiedMillis
                        && size == cur.fileSize) {
                    return cur.index;
                }
                ClassSummaryIndex loaded = load(path);
                cachedCurrent = new CachedSummary(canonicalPath, mtime, size, loaded);
                return loaded;
            }
        } catch (Throwable ignored) {
            return EMPTY;
        }
    }

    public byte[] getClasspathFingerprint() {
        return classpathFingerprint.clone();
    }

    public String getFingerprint() {
        if (emptyInstance) {
            return "empty";
        }
        char[] chars = new char[classpathFingerprint.length * 2];
        for (int i = 0; i < classpathFingerprint.length; i++) {
            int b = classpathFingerprint[i] & 0xFF;
            chars[i * 2] = HEX_CHARS[b >>> 4];
            chars[i * 2 + 1] = HEX_CHARS[b & 0x0F];
        }
        return new String(chars);
    }

    public boolean isEmpty() {
        return emptyInstance || (methodEntryCount == 0 && efEntryCount == 0);
    }

    public int methodCount() {
        return methodEntryCount;
    }

    public int effectivelyFinalFieldCount() {
        return efEntryCount;
    }

    public boolean containsClass(String internalName) {
        if (internalName == null || internalName.isEmpty()) {
            return false;
        }
        return knownClasses.contains(normalizeClassName(internalName));
    }

    public int getMethodFlags(String internalClassName, String methodName, String desc) {
        if (internalClassName == null || methodName == null || desc == null) {
            return -1;
        }
        Map<String, Integer> perClass = methodFlagsByClass.get(normalizeClassName(internalClassName));
        if (perClass == null) {
            return -1;
        }
        Integer flags = perClass.get(methodName + desc);
        return flags != null ? flags.intValue() : -1;
    }

    public boolean isPureMethod(String internalClassName, String methodName, String desc) {
        int flags = getMethodFlags(internalClassName, methodName, desc);
        return flags >= 0 && (flags & EFFECT_FLAGS_MASK) == 0;
    }

    public int getEffectivelyFinalFlags(String ownerInternalName, String fieldName) {
        if (ownerInternalName == null || fieldName == null) {
            return 0;
        }
        String normOwner = normalizeClassName(ownerInternalName);
        if (isFieldInvalidated(normOwner, fieldName)) {
            return 0;
        }
        Map<String, Integer> perOwner = efFlagsByOwner.get(normOwner);
        if (perOwner == null) {
            return 0;
        }
        Integer efFlags = perOwner.get(fieldName);
        return efFlags != null ? efFlags.intValue() : 0;
    }

    public boolean isEffectivelyFinalField(String ownerInternalName, String fieldName) {
        return getEffectivelyFinalFlags(ownerInternalName, fieldName) != 0;
    }

    public static void invalidateField(String ownerInternalName, String fieldName) {
        RewindHooks.invalidateField(normalizeClassName(ownerInternalName), fieldName);
    }

    public static boolean isFieldInvalidated(String ownerInternalName, String fieldName) {
        return RewindHooks.isFieldInvalidated(normalizeClassName(ownerInternalName), fieldName);
    }

    public static void resetCacheForTest() {
        synchronized (CACHE_LOCK) {
            cachedCurrent = null;
        }
    }

    private static String normalizeClassName(String name) {
        if (name == null) {
            return "";
        }
        return name.indexOf('.') >= 0 ? name.replace('.', '/') : name;
    }

    private static String readU16String(DataInputStream in) throws IOException {
        int len = in.readUnsignedShort();
        byte[] bytes = new byte[len];
        in.readFully(bytes);
        return new String(bytes, StandardCharsets.UTF_8);
    }

    private static void writeU16String(DataOutputStream out, String value) throws IOException {
        byte[] bytes = (value == null ? "" : value).getBytes(StandardCharsets.UTF_8);
        if (bytes.length > 0xFFFF) {
            throw new IOException("String exceeds u16 length limit: " + bytes.length);
        }
        out.writeShort(bytes.length);
        out.write(bytes);
    }

    private static Map<String, Map<String, Integer>> freezeNestedMap(Map<String, Map<String, Integer>> raw) {
        Map<String, Map<String, Integer>> frozen = new HashMap<>(raw.size());
        for (Map.Entry<String, Map<String, Integer>> e : raw.entrySet()) {
            frozen.put(e.getKey(), Collections.unmodifiableMap(e.getValue()));
        }
        return Collections.unmodifiableMap(frozen);
    }

    private static String canonicalize(Path path) {
        try {
            return path.toRealPath().normalize().toString();
        } catch (IOException ignored) {
            return path.toAbsolutePath().normalize().toString();
        }
    }

    private static String firstNonBlank(String... candidates) {
        if (candidates == null) {
            return null;
        }
        for (String c : candidates) {
            if (!isBlank(c)) {
                return c.trim();
            }
        }
        return null;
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
