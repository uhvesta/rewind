package dev.rewind.rt;

import java.lang.ref.WeakReference;
import java.lang.reflect.Array;
import java.lang.reflect.Field;
import java.lang.reflect.Modifier;
import java.nio.charset.StandardCharsets;
import java.security.MessageDigest;
import java.security.NoSuchAlgorithmException;
import java.util.ArrayList;
import java.util.Collection;
import java.util.Collections;
import java.util.HashSet;
import java.util.IdentityHashMap;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.TreeMap;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicLong;
import java.util.concurrent.atomic.AtomicReference;
import java.util.regex.Pattern;

/**
 * Single-pass snapshot and diff tracker for mutable, non-synthetic {@code static}
 * fields on loaded user-package classes.
 */
public final class RewindStaticMutationTracker {

    private static final int MAX_DEPTH = 4;
    private static final int MAX_COLLECTION_ELEMENTS = 4096;
    private static final int MAX_STRING_INLINE = 128;
    private static final int MAX_DISPLAY_STRING = 48;

    private static final Pattern LAMBDA_CLASS_PATTERN =
            Pattern.compile("(\\$\\$Lambda)(?:\\$\\d+)?/(?:0x)?[0-9a-fA-F]+");
    private static final Pattern IDENTITY_HASH_PATTERN =
            Pattern.compile("@[0-9a-fA-F]+");

    private static final String[] EXCLUDED_LOGGING_PREFIXES = {
            "org/slf4j/",
            "org/apache/log4j/",
            "ch/qos/logback/",
            "org/apache/logging/log4j/",
            "java/util/logging/"
    };

    private static final ConcurrentHashMap<String, ClassReg> REGISTRY = new ConcurrentHashMap<>();
    private static final Set<String> PENDING_CLINIT = ConcurrentHashMap.newKeySet();

    private RewindStaticMutationTracker() {
    }

    /**
     * Registers a user class for static-field mutation tracking.
     *
     * @param internalName JVM internal name (e.g. {@code com/example/Foo}) or binary name
     * @param loader       the defining classloader (may be {@code null} for bootstrap)
     * @param hasClinit    whether the class declares a {@code <clinit>} method
     */
    public static void registerUserClass(String internalName, ClassLoader loader, boolean hasClinit) {
        if (internalName == null || internalName.isEmpty() || isExcludedLoggingClass(internalName)) {
            return;
        }
        String norm = normalizeInternalName(internalName);
        boolean alreadyClinitDone = !hasClinit || PENDING_CLINIT.remove(norm);
        REGISTRY.compute(norm, (k, existing) -> {
            if (existing != null && sameLoader(existing, loader)) {
                if (alreadyClinitDone) {
                    existing.clinitDone = true;
                }
                return existing;
            }
            ClassReg reg = new ClassReg(norm, loader, hasClinit);
            if (alreadyClinitDone) {
                reg.clinitDone = true;
            }
            return reg;
        });
    }

    /**
     * Marks a class as having completed {@code <clinit>} so {@link #captureSnapshot()} will
     * never trigger class initialization prematurely.
     */
    public static void markClinitDone(String internalName) {
        if (internalName == null || internalName.isEmpty() || isExcludedLoggingClass(internalName)) {
            return;
        }
        String norm = normalizeInternalName(internalName);
        ClassReg reg = REGISTRY.get(norm);
        if (reg != null) {
            reg.clinitDone = true;
        } else {
            PENDING_CLINIT.add(norm);
        }
    }

    /**
     * Captures a single-pass snapshot of all currently initialized user classes' mutable
     * static fields.
     */
    public static Snapshot captureSnapshot() {
        Snapshot snap = new Snapshot();
        for (ClassReg reg : REGISTRY.values()) {
            if (isExcludedLoggingClass(reg.internalName) || (reg.hasClinit && !reg.clinitDone)) {
                continue;
            }
            captureClassInto(snap, reg);
        }
        return snap;
    }

    /**
     * Lazily records the initial post-{@code <clinit>} static-field state of a newly
     * initialized class into {@code baseline} if not already present, ensuring {@code <clinit>}
     * initialization itself never produces false positives.
     */
    public static void ensurePostClinitBaseline(Snapshot baseline, String internalName) {
        if (baseline == null || internalName == null || internalName.isEmpty()
                || isExcludedLoggingClass(internalName)) {
            return;
        }
        String norm = normalizeInternalName(internalName);
        ClassReg reg = REGISTRY.get(norm);
        if (reg == null || (reg.hasClinit && !reg.clinitDone)) {
            return;
        }
        synchronized (baseline) {
            if (baseline.initializedClasses.contains(norm)) {
                return;
            }
            captureClassInto(baseline, reg);
        }
    }

    /**
     * Compares {@code before} and {@code after} snapshots for fields present in both (including
     * post-{@code <clinit>} baselines added via {@link #ensurePostClinitBaseline}), returning
     * formatted strings {@code "PolluterTest -> ClassName.fieldName (before -> after)"}.
     */
    public static List<String> diff(Snapshot before, Snapshot after, String polluterTest) {
        if (before == null || after == null || before == after) {
            return Collections.emptyList();
        }
        String polluter = polluterTest != null ? polluterTest : "<unknown>";

        Map<String, FieldValue> beforeEntries;
        Map<String, FieldValue> afterEntries;
        synchronized (before) {
            beforeEntries = new TreeMap<>(before.entries);
        }
        synchronized (after) {
            afterEntries = new TreeMap<>(after.entries);
        }

        List<String> diffs = new ArrayList<>();
        for (Map.Entry<String, FieldValue> e : beforeEntries.entrySet()) {
            String key = e.getKey();
            FieldValue afterVal = afterEntries.get(key);
            if (afterVal == null) {
                continue;
            }
            FieldValue beforeVal = e.getValue();
            if (!beforeVal.fingerprint.equals(afterVal.fingerprint)) {
                diffs.add(polluter + " -> " + key + " (" + beforeVal.display + " -> " + afterVal.display + ")");
            }
        }
        return diffs;
    }

    /**
     * Clears registered class tracking (for test isolation).
     */
    public static void clearRegistry() {
        REGISTRY.clear();
        PENDING_CLINIT.clear();
    }

    private static void captureClassInto(Snapshot snap, ClassReg reg) {
        Class<?> cls = resolveClass(reg);
        if (cls == null || (!Boolean.getBoolean("rewind.staticMutation.includeDeps")
                && isThirdPartyDependencyClass(cls, reg.internalName))) {
            return;
        }
        Field[] fields;
        try {
            fields = cls.getDeclaredFields();
        } catch (Throwable ignored) {
            return;
        }
        synchronized (snap) {
            snap.initializedClasses.add(reg.internalName);
            for (Field field : fields) {
                if (isIgnoredField(field)) {
                    continue;
                }
                FieldValue fv = readStaticField(field);
                if (fv != null) {
                    snap.entries.put(reg.binaryName + "." + field.getName(), fv);
                }
            }
        }
    }

    private static Class<?> resolveClass(ClassReg reg) {
        WeakReference<Class<?>> cachedRef = reg.resolvedClassRef;
        Class<?> cached = cachedRef != null ? cachedRef.get() : null;
        if (cached != null) {
            return cached;
        }
        ClassLoader cl = reg.bootstrapLoader ? null : reg.loaderRef.get();
        if (!reg.bootstrapLoader && cl == null) {
            return null;
        }
        try {
            Class<?> cls = Class.forName(reg.binaryName, false, cl);
            reg.resolvedClassRef = new WeakReference<>(cls);
            return cls;
        } catch (Throwable ignored) {
            return null;
        }
    }

    private static final String[] DEPENDENCY_PREFIXES = {
            "uk/org/lidalia/slf4jtest/", "com/github/valfirst/slf4jtest/", "com/google/common/",
            "com/google/protobuf/", "com/google/truth/", "com/google/inject/", "com/google/gson/",
            "com/fasterxml/jackson/", "org/springframework/", "io/netty/", "io/grpc/",
            "io/opentelemetry/", "io/micrometer/", "org/mockito/",
            "net/bytebuddy/", "org/junit/", "org/assertj/", "org/hamcrest/", "org/apache/commons/",
            "kotlin/", "kotlinx/", "scala/"
    };

    static boolean isThirdPartyDependencyClass(Class<?> cls, String internalName) {
        if (isExcludedLoggingClass(internalName)) return true;
        for (String prefix : DEPENDENCY_PREFIXES) {
            if (internalName.startsWith(prefix)) return true;
        }
        try {
            java.security.ProtectionDomain domain = cls.getProtectionDomain();
            java.security.CodeSource source = domain == null ? null : domain.getCodeSource();
            if (source == null || source.getLocation() == null) return false;
            String path = source.getLocation().getPath();
            return path.endsWith(".jar") && (path.contains("/.gradle/caches/")
                    || path.contains("/.m2/") || path.contains("/maven/") || path.contains("/caches/modules-"));
        } catch (SecurityException ignored) {
            return false;
        }
    }

    private static boolean infrastructureType(Class<?> type) {
        return type == Class.class || type.getName().contains("Logger")
                || Thread.class.isAssignableFrom(type)
                || java.util.concurrent.Executor.class.isAssignableFrom(type)
                || java.util.concurrent.locks.Lock.class.isAssignableFrom(type)
                || java.util.WeakHashMap.class.isAssignableFrom(type);
    }

    private static boolean isIgnoredField(Field field) {
        int mods = field.getModifiers();
        if (!Modifier.isStatic(mods) || field.isSynthetic()) {
            return true;
        }
        if (Modifier.isFinal(mods)) {
            Class<?> type = field.getType();
            if (type.isPrimitive() || type == String.class || type == Boolean.class || type == Byte.class
                    || type == Short.class || type == Integer.class || type == Long.class
                    || type == Float.class || type == Double.class || type == Character.class
                    || Enum.class.isAssignableFrom(type) || type == Pattern.class || infrastructureType(type)
                    || type == java.lang.reflect.Method.class || type == Field.class
                    || type == java.lang.reflect.Constructor.class
                    || type.getName().equals("java.lang.invoke.VarHandle")) return true;
        }
        String name = field.getName();
        return "$jacocoData".equals(name)
                || "serialVersionUID".equals(name)
                || "$VALUES".equals(name)
                || "ENUM$VALUES".equals(name);
    }

    private static FieldValue readStaticField(Field field) {
        try {
            field.setAccessible(true);
            Object val = field.get(null);
            IdentityHashMap<Object, Boolean> seen = new IdentityHashMap<>();
            return describeValue(val, seen, 0);
        } catch (SecurityException ignored) {
            return null;
        } catch (RuntimeException ignored) {
            return null;
        } catch (Throwable ignored) {
            return null;
        }
    }

    private static FieldValue describeValue(Object val, IdentityHashMap<Object, Boolean> seen, int depth) {
        if (val == null) {
            return new FieldValue("null", "null");
        }
        if (val instanceof Boolean || val instanceof Byte || val instanceof Short || val instanceof Integer) {
            String s = String.valueOf(val);
            return new FieldValue(val.getClass().getSimpleName() + ":" + s, s);
        }
        if (val instanceof Long) {
            String s = String.valueOf(val);
            return new FieldValue("Long:" + s, s + "L");
        }
        if (val instanceof Character) {
            char c = (Character) val;
            return new FieldValue("Character:" + (int) c, "'" + c + "'");
        }
        if (val instanceof Float) {
            float f = (Float) val;
            int bits = Float.floatToIntBits(f);
            String disp = Float.isNaN(f) ? "NaN" : String.valueOf(f);
            return new FieldValue("Float:" + bits, disp);
        }
        if (val instanceof Double) {
            double d = (Double) val;
            long bits = Double.doubleToLongBits(d);
            String disp = Double.isNaN(d) ? "NaN" : String.valueOf(d);
            return new FieldValue("Double:" + bits, disp);
        }
        if (val instanceof String) {
            String s = (String) val;
            String fp = s.length() <= MAX_STRING_INLINE
                    ? "String:" + s.length() + ":" + s
                    : "String:" + s.length() + ":" + sha256Hex(s);
            String disp = "\"" + truncate(s, MAX_DISPLAY_STRING) + "\"";
            return new FieldValue(fp, disp);
        }
        if (val instanceof Enum<?>) {
            Enum<?> e = (Enum<?>) val;
            String fp = "Enum:" + e.getClass().getName() + "#" + e.name() + "#" + e.ordinal();
            String disp = simpleClassName(e.getClass()) + "." + e.name();
            return new FieldValue(fp, disp);
        }

        String idHex = Integer.toHexString(System.identityHashCode(val));
        if (val instanceof AtomicInteger) {
            int v = ((AtomicInteger) val).get();
            return new FieldValue("AtomicInteger:" + v, "AtomicInteger(" + v + ")");
        }
        if (val instanceof AtomicLong) {
            long v = ((AtomicLong) val).get();
            return new FieldValue("AtomicLong:" + v, "AtomicLong(" + v + ")");
        }
        if (val instanceof AtomicBoolean) {
            boolean v = ((AtomicBoolean) val).get();
            return new FieldValue("AtomicBoolean:" + v, "AtomicBoolean(" + v + ")");
        }
        if (val instanceof AtomicReference<?>) {
            if (depth >= MAX_DEPTH || seen.containsKey(val)) {
                return new FieldValue(
                        "AtomicReference:<cycle>",
                        "AtomicReference@<cycle>"
                );
            }
            seen.put(val, Boolean.TRUE);
            try {
                FieldValue inner = describeValue(((AtomicReference<?>) val).get(), seen, depth + 1);
                return new FieldValue(
                        "AtomicReference:" + inner.fingerprint,
                        "AtomicReference:" + inner.canonicalFingerprint,
                        "AtomicReference(" + inner.display + ")"
                );
            } finally {
                seen.remove(val);
            }
        }

        FieldValue jdkVal = describeJdkValue(val, seen, depth);
        if (jdkVal != null) {
            return jdkVal;
        }

        if (depth >= MAX_DEPTH) {
            String canon = "obj:" + normalizeMutationDetail(val.getClass().getName());
            return new FieldValue(
                    "obj:" + val.getClass().getName() + "@" + idHex,
                    canon,
                    normalizeMutationDetail(simpleClassName(val.getClass()) + "@" + idHex)
            );
        }

        if (val instanceof Collection<?>) {
            return describeCollection((Collection<?>) val, seen, depth);
        }
        if (val instanceof Map<?, ?>) {
            return describeMap((Map<?, ?>) val, seen, depth);
        }
        if (val.getClass().isArray()) {
            return describeArray(val, seen, depth);
        }

        if (isLambdaClass(val.getClass())) {
            return describeLambda(val, seen, depth);
        }

        if (depth < MAX_POJO_DEPTH && !isJdkType(val.getClass()) && !skipPojoType(val.getClass())
                && !seen.containsKey(val)) {
            return describePojo(val, seen, depth);
        }

        String canon = "obj:" + normalizeMutationDetail(val.getClass().getName());
        return new FieldValue(
                "obj:" + val.getClass().getName() + "@" + idHex,
                canon,
                normalizeMutationDetail(simpleClassName(val.getClass()) + "@" + idHex)
        );
    }

    private static FieldValue describeJdkValue(Object val, IdentityHashMap<Object, Boolean> seen, int depth) {
        if (val instanceof Class<?>) {
            String name = ((Class<?>) val).getName();
            return new FieldValue("Class:" + name, name + ".class");
        }
        if (val instanceof java.time.Duration
                || val instanceof java.time.Instant
                || val instanceof java.time.LocalDate
                || val instanceof java.time.LocalTime
                || val instanceof java.time.LocalDateTime
                || val instanceof java.time.ZonedDateTime
                || val instanceof java.time.OffsetDateTime
                || val instanceof java.time.OffsetTime
                || val instanceof java.time.Period
                || val instanceof java.time.ZoneId
                || val instanceof java.math.BigInteger
                || val instanceof java.math.BigDecimal
                || val instanceof java.util.UUID
                || val instanceof java.util.Locale
                || val instanceof java.util.Currency
                || val instanceof java.io.File
                || val instanceof java.nio.file.Path
                || val instanceof java.net.URI
                || val instanceof java.nio.charset.Charset) {
            String s = val.toString();
            String clsName = val.getClass().getName();
            return new FieldValue(
                    "jdk:" + clsName + ":" + s,
                    simpleClassName(val.getClass()) + "(" + truncate(s, MAX_DISPLAY_STRING) + ")"
            );
        }
        if (val instanceof Pattern) {
            Pattern p = (Pattern) val;
            String s = p.pattern() + "/" + p.flags();
            return new FieldValue("jdk:Pattern:" + s, "Pattern(" + truncate(s, MAX_DISPLAY_STRING) + ")");
        }
        if (val instanceof java.net.URL) {
            String s = ((java.net.URL) val).toExternalForm();
            return new FieldValue("jdk:URL:" + s, "URL(" + truncate(s, MAX_DISPLAY_STRING) + ")");
        }
        if (val instanceof java.net.InetAddress) {
            String s = ((java.net.InetAddress) val).getHostAddress();
            return new FieldValue("jdk:InetAddress:" + s, "InetAddress(" + s + ")");
        }
        if (val instanceof java.net.InetSocketAddress) {
            java.net.InetSocketAddress addr = (java.net.InetSocketAddress) val;
            String s = addr.getHostString() + ":" + addr.getPort();
            return new FieldValue("jdk:InetSocketAddress:" + s, "InetSocketAddress(" + s + ")");
        }
        if (val instanceof java.util.Optional<?>) {
            java.util.Optional<?> opt = (java.util.Optional<?>) val;
            if (!opt.isPresent()) {
                return new FieldValue("jdk:Optional:empty", "Optional.empty");
            }
            if (depth >= MAX_DEPTH || seen.containsKey(val)) {
                return new FieldValue("jdk:Optional:<cycle>", "Optional(<cycle>)");
            }
            seen.put(val, Boolean.TRUE);
            try {
                FieldValue inner = describeValue(opt.get(), seen, depth + 1);
                return new FieldValue(
                        "jdk:Optional:" + inner.fingerprint,
                        "jdk:Optional:" + inner.canonicalFingerprint,
                        "Optional(" + inner.display + ")"
                );
            } finally {
                seen.remove(val);
            }
        }
        if (val instanceof java.util.OptionalInt) {
            java.util.OptionalInt o = (java.util.OptionalInt) val;
            String s = o.isPresent() ? Integer.toString(o.getAsInt()) : "empty";
            return new FieldValue("jdk:OptionalInt:" + s, "OptionalInt(" + s + ")");
        }
        if (val instanceof java.util.OptionalLong) {
            java.util.OptionalLong o = (java.util.OptionalLong) val;
            String s = o.isPresent() ? Long.toString(o.getAsLong()) : "empty";
            return new FieldValue("jdk:OptionalLong:" + s, "OptionalLong(" + s + ")");
        }
        if (val instanceof java.util.OptionalDouble) {
            java.util.OptionalDouble o = (java.util.OptionalDouble) val;
            String s = o.isPresent() ? Long.toString(Double.doubleToLongBits(o.getAsDouble())) : "empty";
            String disp = o.isPresent() ? Double.toString(o.getAsDouble()) : "empty";
            return new FieldValue("jdk:OptionalDouble:" + s, "OptionalDouble(" + disp + ")");
        }
        return null;
    }

    private static FieldValue describeLambda(Object val, IdentityHashMap<Object, Boolean> seen, int depth) {
        Class<?> cls = val.getClass();
        String rawName = cls.getName();
        String normName = normalizeMutationDetail(rawName);
        String disp = simpleClassName(cls) + "@<id>";
        if (depth >= MAX_DEPTH || seen.containsKey(val)) {
            return new FieldValue("lambda:" + rawName, "lambda:" + normName, disp);
        }
        Field[] fields;
        try {
            fields = cls.getDeclaredFields();
            java.util.Arrays.sort(fields, java.util.Comparator.comparing(Field::getName));
        } catch (Throwable ignored) {
            return new FieldValue("lambda:" + rawName, "lambda:" + normName, disp);
        }
        List<String> fpParts = new ArrayList<>();
        List<String> canonParts = new ArrayList<>();
        seen.put(val, Boolean.TRUE);
        try {
            for (Field field : fields) {
                if (fpParts.size() >= MAX_POJO_FIELDS) break;
                int mods = field.getModifiers();
                if (Modifier.isStatic(mods) || skipPojoType(field.getType())) continue;
                try {
                    field.setAccessible(true);
                    Object child = field.get(val);
                    if (child != null && skipPojoType(child.getClass())) continue;
                    FieldValue cfv = describeValue(child, seen, depth + 1);
                    fpParts.add(field.getName() + "=" + cfv.fingerprint);
                    canonParts.add(field.getName() + "=" + cfv.canonicalFingerprint);
                } catch (Throwable ignored) {
                    // Ignore inaccessible captured fields.
                }
            }
        } finally {
            seen.remove(val);
        }
        if (fpParts.isEmpty()) {
            // Non-capturing (stateless) lambda: normalize volatile JVM $$Lambda$N/0x... suffix
            // so functionally equivalent stateless lambdas from the same host (e.g. <clinit> vs reset())
            // do not produce spurious (X -> X) diffs while still detecting null/type/host changes.
            return new FieldValue("lambda:" + normName, "lambda:" + normName, disp);
        }
        String fpDigest = sha256OfList(fpParts, fpParts.size());
        String canonDigest = sha256OfList(canonParts, canonParts.size());
        return new FieldValue(
                "lambda:" + normName + ":" + fpDigest,
                "lambda:" + normName + ":" + canonDigest,
                disp
        );
    }

    private static final int MAX_POJO_DEPTH = 3;
    private static final int MAX_POJO_FIELDS = 32;

    private static boolean isJdkType(Class<?> type) {
        String name = type.getName();
        return name.startsWith("java.") || name.startsWith("javax.") || name.startsWith("jdk.")
                || name.startsWith("sun.") || name.startsWith("com.sun.");
    }

    private static boolean isLambdaClass(Class<?> type) {
        return type.getName().contains("$$Lambda");
    }

    private static boolean skipPojoType(Class<?> type) {
        return infrastructureType(type) || ClassLoader.class.isAssignableFrom(type)
                || WeakReference.class.isAssignableFrom(type)
                || java.lang.ref.SoftReference.class.isAssignableFrom(type);
    }

    private static FieldValue describePojo(Object val, IdentityHashMap<Object, Boolean> seen, int depth) {
        seen.put(val, Boolean.TRUE);
        List<String> fpParts = new ArrayList<>();
        List<String> canonParts = new ArrayList<>();
        try {
            for (Class<?> cls = val.getClass(); cls != null && !isJdkType(cls)
                    && fpParts.size() < MAX_POJO_FIELDS; cls = cls.getSuperclass()) {
                Field[] fields;
                try {
                    fields = cls.getDeclaredFields();
                    java.util.Arrays.sort(fields, java.util.Comparator.comparing(Field::getName));
                } catch (Throwable ignored) {
                    continue;
                }
                for (Field field : fields) {
                    if (fpParts.size() >= MAX_POJO_FIELDS) break;
                    int mods = field.getModifiers();
                    if (Modifier.isStatic(mods) || Modifier.isTransient(mods) || field.isSynthetic()
                            || skipPojoType(field.getType())) continue;
                    try {
                        field.setAccessible(true);
                        Object child = field.get(val);
                        if (child != null && skipPojoType(child.getClass())) continue;
                        FieldValue cfv = describeValue(child, seen, depth + 1);
                        fpParts.add(field.getName() + "=" + cfv.fingerprint);
                        canonParts.add(field.getName() + "=" + cfv.canonicalFingerprint);
                    } catch (Throwable ignored) {
                        // An inaccessible field should not hide the remaining state.
                    }
                }
            }
            String fpDigest = sha256OfList(fpParts, fpParts.size());
            String canonDigest = sha256OfList(canonParts, canonParts.size());
            String clsName = val.getClass().getName();
            return new FieldValue(
                    "obj:" + clsName + ":" + fpDigest,
                    "obj:" + normalizeMutationDetail(clsName) + ":" + canonDigest,
                    simpleClassName(val.getClass()) + "(#" + canonDigest.substring(0, 8) + ")");
        } finally {
            seen.remove(val);
        }
    }

    private static FieldValue describeCollection(
            Collection<?> col,
            IdentityHashMap<Object, Boolean> seen,
            int depth
    ) {
        String clsName = col.getClass().getName();
        String simple = simpleClassName(col.getClass());
        if (seen.containsKey(col)) {
            return new FieldValue("cycle:" + clsName, simple + "@<cycle>");
        }
        seen.put(col, Boolean.TRUE);
        try {
            int size = col.size();
            List<String> elemFps = new ArrayList<>(Math.min(size, MAX_COLLECTION_ELEMENTS));
            List<String> elemCanons = new ArrayList<>(Math.min(size, MAX_COLLECTION_ELEMENTS));
            int count = 0;
            for (Object elem : col) {
                if (count >= MAX_COLLECTION_ELEMENTS) {
                    break;
                }
                FieldValue efv = describeValue(elem, seen, depth + 1);
                elemFps.add(efv.fingerprint);
                elemCanons.add(efv.canonicalFingerprint);
                count++;
            }
            if (col instanceof Set<?>) {
                Collections.sort(elemFps);
                Collections.sort(elemCanons);
            }
            String digest = sha256OfList(elemFps, size);
            String canonDigest = sha256OfList(elemCanons, size);
            String shortHash = canonDigest.substring(0, 8);
            String fp = "Collection:" + clsName + ":size=" + size + ":" + digest;
            String canonFp = "Collection:" + normalizeMutationDetail(clsName) + ":size=" + size + ":" + canonDigest;
            String disp = simple + "(size=" + size + ",#" + shortHash + ")";
            return new FieldValue(fp, canonFp, disp);
        } catch (Throwable t) {
            return new FieldValue(
                    "Collection:" + clsName + ":err",
                    "Collection:" + normalizeMutationDetail(clsName) + ":err",
                    simple + "@<err>"
            );
        } finally {
            seen.remove(col);
        }
    }

    private static FieldValue describeMap(
            Map<?, ?> map,
            IdentityHashMap<Object, Boolean> seen,
            int depth
    ) {
        String clsName = map.getClass().getName();
        String simple = simpleClassName(map.getClass());
        if (seen.containsKey(map)) {
            return new FieldValue("cycle:" + clsName, simple + "@<cycle>");
        }
        seen.put(map, Boolean.TRUE);
        try {
            int size = map.size();
            List<String> entryFps = new ArrayList<>(Math.min(size, MAX_COLLECTION_ELEMENTS));
            List<String> entryCanons = new ArrayList<>(Math.min(size, MAX_COLLECTION_ELEMENTS));
            int count = 0;
            for (Map.Entry<?, ?> entry : map.entrySet()) {
                if (count >= MAX_COLLECTION_ELEMENTS) {
                    break;
                }
                FieldValue kFv = describeValue(entry.getKey(), seen, depth + 1);
                FieldValue vFv = describeValue(entry.getValue(), seen, depth + 1);
                entryFps.add(kFv.fingerprint + "=>" + vFv.fingerprint);
                entryCanons.add(kFv.canonicalFingerprint + "=>" + vFv.canonicalFingerprint);
                count++;
            }
            Collections.sort(entryFps);
            Collections.sort(entryCanons);
            String digest = sha256OfList(entryFps, size);
            String canonDigest = sha256OfList(entryCanons, size);
            String shortHash = canonDigest.substring(0, 8);
            String fp = "Map:" + clsName + ":size=" + size + ":" + digest;
            String canonFp = "Map:" + normalizeMutationDetail(clsName) + ":size=" + size + ":" + canonDigest;
            String disp = simple + "(size=" + size + ",#" + shortHash + ")";
            return new FieldValue(fp, canonFp, disp);
        } catch (Throwable t) {
            return new FieldValue(
                    "Map:" + clsName + ":err",
                    "Map:" + normalizeMutationDetail(clsName) + ":err",
                    simple + "@<err>"
            );
        } finally {
            seen.remove(map);
        }
    }

    private static FieldValue describeArray(
            Object arr,
            IdentityHashMap<Object, Boolean> seen,
            int depth
    ) {
        Class<?> cls = arr.getClass();
        String clsName = cls.getName();
        String compSimple = simpleClassName(cls.getComponentType());
        if (seen.containsKey(arr)) {
            return new FieldValue("cycle:" + clsName, compSimple + "[]@<cycle>");
        }
        seen.put(arr, Boolean.TRUE);
        try {
            int len = Array.getLength(arr);
            int limit = Math.min(len, MAX_COLLECTION_ELEMENTS);
            List<String> itemFps = new ArrayList<>(limit);
            List<String> itemCanons = null;
            if (arr instanceof boolean[]) {
                boolean[] a = (boolean[]) arr;
                for (int i = 0; i < limit; i++) {
                    itemFps.add(Boolean.toString(a[i]));
                }
            } else if (arr instanceof byte[]) {
                byte[] a = (byte[]) arr;
                for (int i = 0; i < limit; i++) {
                    itemFps.add(Byte.toString(a[i]));
                }
            } else if (arr instanceof short[]) {
                short[] a = (short[]) arr;
                for (int i = 0; i < limit; i++) {
                    itemFps.add(Short.toString(a[i]));
                }
            } else if (arr instanceof char[]) {
                char[] a = (char[]) arr;
                for (int i = 0; i < limit; i++) {
                    itemFps.add(Integer.toString(a[i]));
                }
            } else if (arr instanceof int[]) {
                int[] a = (int[]) arr;
                for (int i = 0; i < limit; i++) {
                    itemFps.add(Integer.toString(a[i]));
                }
            } else if (arr instanceof long[]) {
                long[] a = (long[]) arr;
                for (int i = 0; i < limit; i++) {
                    itemFps.add(Long.toString(a[i]));
                }
            } else if (arr instanceof float[]) {
                float[] a = (float[]) arr;
                for (int i = 0; i < limit; i++) {
                    itemFps.add(Integer.toString(Float.floatToIntBits(a[i])));
                }
            } else if (arr instanceof double[]) {
                double[] a = (double[]) arr;
                for (int i = 0; i < limit; i++) {
                    itemFps.add(Long.toString(Double.doubleToLongBits(a[i])));
                }
            } else {
                itemCanons = new ArrayList<>(limit);
                Object[] a = (Object[]) arr;
                for (int i = 0; i < limit; i++) {
                    FieldValue ifv = describeValue(a[i], seen, depth + 1);
                    itemFps.add(ifv.fingerprint);
                    itemCanons.add(ifv.canonicalFingerprint);
                }
            }
            String digest = sha256OfList(itemFps, len);
            String canonDigest = itemCanons != null ? sha256OfList(itemCanons, len) : digest;
            String shortHash = canonDigest.substring(0, 8);
            String fp = "Array:" + clsName + ":len=" + len + ":" + digest;
            String canonFp = "Array:" + normalizeMutationDetail(clsName) + ":len=" + len + ":" + canonDigest;
            String disp = compSimple + "[" + len + "]#" + shortHash;
            return new FieldValue(fp, canonFp, disp);
        } finally {
            seen.remove(arr);
        }
    }

    private static String sha256OfList(List<String> items, int totalSize) {
        try {
            MessageDigest md = MessageDigest.getInstance("SHA-256");
            md.update(Integer.toString(totalSize).getBytes(StandardCharsets.UTF_8));
            md.update((byte) '|');
            for (String item : items) {
                byte[] bytes = item.getBytes(StandardCharsets.UTF_8);
                md.update(Integer.toString(bytes.length).getBytes(StandardCharsets.UTF_8));
                md.update((byte) ':');
                md.update(bytes);
            }
            return EventLog.toLowerHex(md.digest());
        } catch (NoSuchAlgorithmException e) {
            return Integer.toHexString(items.hashCode());
        }
    }

    private static String sha256Hex(String s) {
        try {
            MessageDigest md = MessageDigest.getInstance("SHA-256");
            return EventLog.toLowerHex(md.digest(s.getBytes(StandardCharsets.UTF_8)));
        } catch (NoSuchAlgorithmException e) {
            return Integer.toHexString(s.hashCode());
        }
    }

    private static String truncate(String s, int maxLen) {
        if (s.length() <= maxLen) {
            return s;
        }
        return s.substring(0, maxLen) + "...";
    }

    /**
     * Normalizes volatile JVM lambda class suffixes ({@code $$Lambda$123/0x...}) and object
     * identity hashes ({@code @1a2b3c}) in mutation detail strings.
     */
    public static String normalizeMutationDetail(String detail) {
        if (detail == null || detail.isEmpty()) {
            return detail;
        }
        String norm = LAMBDA_CLASS_PATTERN.matcher(detail).replaceAll("$1");
        return IDENTITY_HASH_PATTERN.matcher(norm).replaceAll("@<id>");
    }

    private static String simpleClassName(Class<?> cls) {
        if (cls == null) {
            return "Object";
        }
        String simple = cls.getSimpleName();
        if (!simple.isEmpty()) {
            return normalizeMutationDetail(simple);
        }
        String name = cls.getName();
        int dot = name.lastIndexOf('.');
        String base = dot >= 0 ? name.substring(dot + 1) : name;
        return normalizeMutationDetail(base);
    }

    public static boolean isExcludedLoggingClass(String internalName) {
        if (internalName == null || internalName.isEmpty()) {
            return false;
        }
        String norm = normalizeInternalName(internalName);
        for (String prefix : EXCLUDED_LOGGING_PREFIXES) {
            if (norm.startsWith(prefix)) {
                return true;
            }
        }
        return false;
    }

    private static String normalizeInternalName(String name) {
        return name.replace('.', '/');
    }

    private static boolean sameLoader(ClassReg reg, ClassLoader loader) {
        if (reg.bootstrapLoader) {
            return loader == null;
        }
        return loader != null && reg.loaderRef.get() == loader;
    }

    /**
     * Immutable-to-callers snapshot of static field values at a point in time.
     */
    public static final class Snapshot {
        final Set<String> initializedClasses = new HashSet<>();
        final Map<String, FieldValue> entries = new TreeMap<>();

        Snapshot() {
        }
    }

    private static final class FieldValue {
        final String fingerprint;
        final String canonicalFingerprint;
        final String display;

        FieldValue(String fingerprint, String display) {
            this(fingerprint, fingerprint, display);
        }

        FieldValue(String fingerprint, String canonicalFingerprint, String display) {
            this.fingerprint = fingerprint;
            this.canonicalFingerprint = canonicalFingerprint;
            this.display = display;
        }
    }

    private static final class ClassReg {
        final String internalName;
        final String binaryName;
        final boolean bootstrapLoader;
        final WeakReference<ClassLoader> loaderRef;
        final boolean hasClinit;
        volatile boolean clinitDone;
        volatile WeakReference<Class<?>> resolvedClassRef;

        ClassReg(String internalName, ClassLoader loader, boolean hasClinit) {
            this.internalName = internalName;
            this.binaryName = internalName.replace('/', '.');
            this.bootstrapLoader = loader == null;
            this.loaderRef = loader == null ? null : new WeakReference<>(loader);
            this.hasClinit = hasClinit;
            this.clinitDone = !hasClinit;
        }
    }
}
