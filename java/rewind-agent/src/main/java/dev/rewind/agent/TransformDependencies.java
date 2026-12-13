package dev.rewind.agent;

import java.util.HashMap;
import java.util.Map;
import java.util.TreeMap;

/**
 * Records the metadata of other classes that one class transformation consulted (field flags and
 * superclass chains via {@link FieldMetaCache}, supertypes and interfaces via
 * {@link RewindTypeFilter#readTypeInfo}), so a {@link BytecodeCache} entry is reused only while every
 * recorded answer is unchanged (audit A1 CA-04).
 *
 * <p>Storage is two-level: the base key (class bytes, agent, flags) maps to the list of dependency
 * names; the transformed bytes live under {@link BytecodeCache#dependencyKey}(base key, names and
 * their values). A lookup evaluates the recorded names against current metadata and can only find
 * bytes produced by a transformation that saw exactly the same answers.
 */
final class TransformDependencies {

    static final String FIELD_META = "F:";
    static final String TYPE_INFO = "T:";

    private static final Object ABSENT = new Object();

    private static final class Recording {
        final HashMap<String, Object> fieldMeta = new HashMap<String, Object>();
        final HashMap<String, Object> typeInfo = new HashMap<String, Object>();
    }

    private static final ThreadLocal<Recording> ACTIVE = new ThreadLocal<Recording>();

    private TransformDependencies() {
    }

    static void begin() {
        ACTIVE.set(new Recording());
    }

    static void clear() {
        if (ACTIVE.get() != null) {
            ACTIVE.remove();
        }
    }

    /** Ends recording; null when no recording was active. */
    static TreeMap<String, String> end() {
        Recording r = ACTIVE.get();
        ACTIVE.remove();
        if (r == null) {
            return null;
        }
        TreeMap<String, String> out = new TreeMap<String, String>();
        for (Map.Entry<String, Object> e : r.fieldMeta.entrySet()) {
            Object v = e.getValue();
            out.put(FIELD_META + e.getKey(),
                    describeFieldMeta(v == ABSENT ? null : (FieldMetaCache.ClassFieldInfo) v));
        }
        for (Map.Entry<String, Object> e : r.typeInfo.entrySet()) {
            Object v = e.getValue();
            out.put(TYPE_INFO + e.getKey(),
                    describeTypeInfo(v == ABSENT ? null : (RewindTypeFilter.TypeInfo) v));
        }
        return out;
    }

    static void recordFieldMeta(String internalName, FieldMetaCache.ClassFieldInfo info) {
        Recording r = ACTIVE.get();
        if (r != null && internalName != null && !r.fieldMeta.containsKey(internalName)) {
            r.fieldMeta.put(internalName, info != null ? info : ABSENT);
        }
    }

    static void recordTypeInfo(String internalName, RewindTypeFilter.TypeInfo info) {
        Recording r = ACTIVE.get();
        if (r != null && internalName != null && !r.typeInfo.containsKey(internalName)) {
            r.typeInfo.put(internalName, info != null ? info : ABSENT);
        }
    }

    /** Current values of the named dependencies, or null if a name is not understood. */
    static TreeMap<String, String> evaluate(String[] names, ClassLoader loader, FieldMetaCache fieldMetaCache) {
        TreeMap<String, String> out = new TreeMap<String, String>();
        for (String name : names) {
            if (name.startsWith(FIELD_META)) {
                String cls = name.substring(FIELD_META.length());
                out.put(name, describeFieldMeta(fieldMetaCache.getClassFieldInfo(loader, cls)));
            } else if (name.startsWith(TYPE_INFO)) {
                String cls = name.substring(TYPE_INFO.length());
                out.put(name, describeTypeInfo(RewindTypeFilter.readTypeInfo(loader, cls)));
            } else {
                return null;
            }
        }
        return out;
    }

    /** Cached transformation of the class whose base key is {@code baseKey}, valid in the current world. */
    static byte[] lookup(String baseKey, ClassLoader loader, FieldMetaCache fieldMetaCache) {
        try {
            String[] names = BytecodeCache.getDependencyNames(baseKey);
            if (names == null) {
                return null;
            }
            TreeMap<String, String> current = evaluate(names, loader, fieldMetaCache);
            if (current == null) {
                return null;
            }
            return BytecodeCache.get(BytecodeCache.dependencyKey(baseKey, current));
        } catch (RuntimeException | LinkageError corruptOrUnreadable) {
            // A damaged manifest or unreadable dependency is a miss; the class is transformed afresh.
            return null;
        }
    }

    /** Ends the active recording and stores {@code transformed} under it; no-op without a recording. */
    static void store(String baseKey, byte[] transformed) {
        TreeMap<String, String> deps = end();
        if (deps == null) {
            return;
        }
        BytecodeCache.putDependencyNames(baseKey, deps.keySet());
        BytecodeCache.put(BytecodeCache.dependencyKey(baseKey, deps), transformed);
    }

    static String describeFieldMeta(FieldMetaCache.ClassFieldInfo info) {
        if (info == null) {
            return "-";
        }
        return info.flagsSummary + "|c=" + (info.hasClinit ? '1' : '0');
    }

    static String describeTypeInfo(RewindTypeFilter.TypeInfo info) {
        if (info == null) {
            return "-";
        }
        StringBuilder sb = new StringBuilder();
        sb.append(info.superName != null ? info.superName : "").append("|i=").append(info.isInterface ? '1' : '0');
        for (String iface : info.interfaces) {
            sb.append('|').append(iface);
        }
        return sb.toString();
    }
}
