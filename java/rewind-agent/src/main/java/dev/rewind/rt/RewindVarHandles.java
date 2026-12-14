package dev.rewind.rt;

import java.lang.ref.ReferenceQueue;
import java.lang.ref.WeakReference;
import java.lang.reflect.Field;
import java.lang.reflect.Modifier;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.util.HashMap;
import java.util.Map;
import java.util.concurrent.atomic.AtomicIntegerArray;
import java.util.concurrent.atomic.AtomicIntegerFieldUpdater;
import java.util.concurrent.atomic.AtomicLongArray;
import java.util.concurrent.atomic.AtomicLongFieldUpdater;
import java.util.concurrent.atomic.AtomicReferenceArray;
import java.util.concurrent.atomic.AtomicReferenceFieldUpdater;

/**
 * VarHandle memory-location identity and the weak-memory hooks of rewritten VarHandle / atomic call sites
 * (A1:BC-06, BC-11, BC-12, BC-13).
 *
 * <p>A VarHandle names a memory location only together with its coordinates. The transformer registers every
 * handle created by instrumented code ({@code Lookup.findVarHandle}, {@code findStaticVarHandle},
 * {@code unreflectVarHandle}, {@code MethodHandles.arrayElementVarHandle}, and {@code withInvoke*Behavior}
 * derivations), and the location of an access is then canonical:
 * <ul>
 *   <li>field handles use the same {@code (receiver, "owner#name")} key as the plain field hooks (static fields:
 *   the interned owner name as target), so VarHandle and plain accesses of one field share one history and
 *   distinct handles for the same field do not split it;</li>
 *   <li>array element handles use {@code (array, "[index]")}, so distinct elements never alias;</li>
 *   <li>handles of any other origin (created in uninstrumented code, byte-array/ByteBuffer views, memory segments)
 *   have no known location: they keep happens-before edges keyed by handle identity but never take part in
 *   stale-read substitution (a recorded coverage gap instead of a possibly wrong value).</li>
 * </ul>
 *
 * <p>The old value of a {@code set*} is read here, never by a synthetic signature-polymorphic call in the program
 * (an exact handle rejects any guessed call-site type), and only for known, stale-eligible locations.
 */
public final class RewindVarHandles {

    static final String VARHANDLE_OWNER = "java/lang/invoke/VarHandle";

    static final int KIND_INSTANCE_FIELD = 1;
    static final int KIND_STATIC_FIELD = 2;
    static final int KIND_ARRAY_ELEMENT = 3;
    static final int KIND_BYTE_ARRAY_VIEW = 4;
    static final int KIND_BYTE_BUFFER_VIEW = 5;

    /** Canonical location family of one registered VarHandle. */
    static final class Location {
        final int kind;
        /** Owner internal name for field handles, null for array element handles. */
        final String owner;
        final String fieldName;
        final String fieldId;
        final String descriptor;
        /** Interned owner name: the target the plain static-field hooks use ({@code ldc owner}). */
        final Object staticTarget;
        final WeakReference<Class<?>> declaringClassRef;
        final int fieldAccess;
        final boolean ownerIsEnum;
        final boolean resolvedDeclaring;
        final ByteOrder byteOrder;

        Location(int kind, String owner, String fieldName) {
            this(kind, owner, fieldName, "", null, 0, false, false, null);
        }

        Location(int kind, String owner, String fieldName, String descriptor) {
            this(kind, owner, fieldName, descriptor, null, 0, false, false, null);
        }

        Location(int kind, String owner, String fieldName, String descriptor, ByteOrder byteOrder) {
            this(kind, owner, fieldName, descriptor, null, 0, false, false, byteOrder);
        }

        Location(
                int kind,
                String owner,
                String fieldName,
                String descriptor,
                Class<?> declaringClass,
                int fieldAccess,
                boolean ownerIsEnum,
                boolean resolvedDeclaring
        ) {
            this(kind, owner, fieldName, descriptor, declaringClass, fieldAccess, ownerIsEnum, resolvedDeclaring, null);
        }

        Location(
                int kind,
                String owner,
                String fieldName,
                String descriptor,
                Class<?> declaringClass,
                int fieldAccess,
                boolean ownerIsEnum,
                boolean resolvedDeclaring,
                ByteOrder byteOrder
        ) {
            this.kind = kind;
            this.owner = owner;
            this.fieldName = fieldName;
            this.fieldId = owner != null ? owner + "#" + fieldName : null;
            this.descriptor = descriptor != null ? descriptor : "";
            this.staticTarget = kind == KIND_STATIC_FIELD && owner != null ? owner : null;
            this.declaringClassRef = declaringClass != null ? new WeakReference<Class<?>>(declaringClass) : null;
            this.fieldAccess = fieldAccess;
            this.ownerIsEnum = ownerIsEnum;
            this.resolvedDeclaring = resolvedDeclaring;
            this.byteOrder = byteOrder;
        }

        /**
         * Known locations take part in stale reads. (Open, pre-existing: plain writes of a volatile field are not
         * recorded in stale history, so a VarHandle plain-mode read of a volatile field that is also written
         * plainly can be offered a value a happens-before-later volatile write overwrote; see F-JVMSEM-06.)
         * View handles with unknown byte order never take part in stale substitution.
         */
        boolean staleEligible() {
            if ((kind == KIND_BYTE_ARRAY_VIEW || kind == KIND_BYTE_BUFFER_VIEW) && byteOrder == null) {
                return false;
            }
            return true;
        }
    }

    private static final class Key extends WeakReference<Object> {
        private final int hash;

        Key(Object referent, ReferenceQueue<Object> queue) {
            super(referent, queue);
            this.hash = System.identityHashCode(referent);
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
            Object a = get();
            return a != null && a == ((Key) o).get();
        }
    }

    private static final class BufferRoot {
    }

    private static final class BufferBacking {
        final Object root;
        final long baseOffset;

        BufferBacking(Object root, long baseOffset) {
            this.root = root;
            this.baseOffset = baseOffset;
        }
    }

    private static final Object LOCK = new Object();
    private static final ReferenceQueue<Object> QUEUE = new ReferenceQueue<Object>();
    private static final Map<Key, Location> REGISTRY = new HashMap<Key, Location>();
    /** Unknown handles already reported as a coverage gap (identity, weak). */
    private static final Map<Key, Boolean> REPORTED_UNKNOWN = new HashMap<Key, Boolean>();
    private static final ReferenceQueue<Object> BUFFER_QUEUE = new ReferenceQueue<Object>();
    /** Weak lineage map for ByteBuffer instances -> (canonical backing root, byte offset). */
    private static final Map<Key, BufferBacking> BUFFER_BACKINGS = new HashMap<Key, BufferBacking>();

    private RewindVarHandles() {
    }

    // ---------------------------------------------------------------------------------------------------------
    // Registration (emitted right after the program's own factory call; never changes its result)
    // ---------------------------------------------------------------------------------------------------------

    static String fieldDescriptor(Class<?> type) {
        if (type == null) {
            return "";
        }
        if (type.isPrimitive()) {
            if (type == int.class) return "I";
            if (type == boolean.class) return "Z";
            if (type == long.class) return "J";
            if (type == double.class) return "D";
            if (type == float.class) return "F";
            if (type == byte.class) return "B";
            if (type == char.class) return "C";
            if (type == short.class) return "S";
            if (type == void.class) return "V";
            return "";
        }
        if (type.isArray()) {
            return type.getName().replace('.', '/');
        }
        return "L" + type.getName().replace('.', '/') + ";";
    }

    /** After {@code Lookup.findVarHandle} / {@code findStaticVarHandle}. */
    public static void registerFieldHandle(Object vh, Class<?> recv, String name, boolean isStatic) {
        registerFieldHandle(vh, recv, name, null, isStatic);
    }

    /** After {@code Lookup.findVarHandle} / {@code findStaticVarHandle}, recording field type descriptor. */
    public static void registerFieldHandle(
            Object vh, Class<?> recv, String name, Class<?> fieldType, boolean isStatic) {
        if (vh == null || recv == null || name == null) {
            return;
        }
        String descriptor = fieldDescriptor(fieldType);
        Field declared = RewindScheduler.findDeclaringField(recv, name, descriptor);
        Class<?> declaringClass = declared != null ? declared.getDeclaringClass() : recv;
        if (descriptor.isEmpty() && declared != null) {
            descriptor = fieldDescriptor(declared.getType());
        }
        String owner = declaringClass.getName().replace('.', '/');
        int fieldAccess = declared != null
                ? (declared.getModifiers() | (declared.isSynthetic() ? RewindStaticUndoLog.ACCESS_SYNTHETIC : 0))
                : 0;
        put(vh, new Location(
                isStatic ? KIND_STATIC_FIELD : KIND_INSTANCE_FIELD,
                owner,
                name,
                descriptor,
                declaringClass,
                fieldAccess,
                declaringClass.isEnum(),
                declared != null));
    }

    /** After {@code Lookup.unreflectVarHandle}. */
    public static void registerReflectedFieldHandle(Object vh, Field field) {
        if (vh == null || field == null) {
            return;
        }
        boolean isStatic = Modifier.isStatic(field.getModifiers());
        Class<?> declaringClass = field.getDeclaringClass();
        int fieldAccess = field.getModifiers() | (field.isSynthetic() ? RewindStaticUndoLog.ACCESS_SYNTHETIC : 0);
        put(vh, new Location(
                isStatic ? KIND_STATIC_FIELD : KIND_INSTANCE_FIELD,
                declaringClass.getName().replace('.', '/'),
                field.getName(),
                fieldDescriptor(field.getType()),
                declaringClass,
                fieldAccess,
                declaringClass.isEnum(),
                true));
    }

    /** After {@code MethodHandles.arrayElementVarHandle}. */
    public static void registerArrayElementHandle(Object vh) {
        if (vh == null) {
            return;
        }
        put(vh, new Location(KIND_ARRAY_ELEMENT, null, null));
    }

    /** After {@code MethodHandles.byteArrayViewVarHandle}. */
    public static void registerByteArrayViewHandle(Object vh) {
        registerByteArrayViewHandle(vh, null, null);
    }

    /** After {@code MethodHandles.byteArrayViewVarHandle}. */
    public static void registerByteArrayViewHandle(Object vh, Class<?> viewArrayClass) {
        registerByteArrayViewHandle(vh, viewArrayClass, null);
    }

    /** After {@code MethodHandles.byteArrayViewVarHandle}. */
    public static void registerByteArrayViewHandle(Object vh, Class<?> viewArrayClass, ByteOrder byteOrder) {
        if (vh == null) {
            return;
        }
        put(vh, new Location(
                KIND_BYTE_ARRAY_VIEW, null, null, viewElementDescriptor(vh, viewArrayClass), byteOrder));
    }

    /** After {@code MethodHandles.byteBufferViewVarHandle}. */
    public static void registerByteBufferViewHandle(Object vh) {
        registerByteBufferViewHandle(vh, null, null);
    }

    /** After {@code MethodHandles.byteBufferViewVarHandle}. */
    public static void registerByteBufferViewHandle(Object vh, Class<?> viewArrayClass) {
        registerByteBufferViewHandle(vh, viewArrayClass, null);
    }

    /** After {@code MethodHandles.byteBufferViewVarHandle}. */
    public static void registerByteBufferViewHandle(Object vh, Class<?> viewArrayClass, ByteOrder byteOrder) {
        if (vh == null) {
            return;
        }
        put(vh, new Location(
                KIND_BYTE_BUFFER_VIEW, null, null, viewElementDescriptor(vh, viewArrayClass), byteOrder));
    }

    public static int captureByteBufferPosition(ByteBuffer bb) {
        return bb != null ? bb.position() : 0;
    }

    public static void registerByteBufferDuplicateOrReadOnly(ByteBuffer source, ByteBuffer derived) {
        registerByteBufferAlias(source, derived, 0L);
    }

    public static void registerByteBufferSlice(ByteBuffer source, ByteBuffer derived, int offset) {
        if (offset < 0) {
            return;
        }
        registerByteBufferAlias(source, derived, (long) offset);
    }

    public static void registerByteBufferAlignedSlice(
            ByteBuffer source, ByteBuffer derived, int pos, int unitSize) {
        if (source == null || derived == null) {
            return;
        }
        long alignedOffset = RewindVarHandleSupport.byteBufferAlignedOffset(source, pos, unitSize);
        if (alignedOffset >= 0L) {
            registerByteBufferAlias(source, derived, alignedOffset);
        }
    }

    private static void registerByteBufferAlias(ByteBuffer source, ByteBuffer derived, long deltaOffset) {
        if (source == null || derived == null || source == derived || deltaOffset < 0L) {
            return;
        }
        byte[] arr = null;
        int arrOffset = 0;
        if (source.hasArray()) {
            try {
                arr = source.array();
                if (arr != null) {
                    arrOffset = source.arrayOffset();
                }
            } catch (Throwable ignored) {
                arr = null;
            }
        }
        synchronized (LOCK) {
            expungeLocked();
            BufferBacking base = BUFFER_BACKINGS.get(new Key(source, null));
            if (base == null) {
                if (arr != null) {
                    base = new BufferBacking(arr, (long) arrOffset);
                } else {
                    base = new BufferBacking(new BufferRoot(), 0L);
                }
                BUFFER_BACKINGS.put(new Key(source, BUFFER_QUEUE), base);
            }
            long derivedOffset = base.baseOffset + deltaOffset;
            if (derivedOffset >= 0L) {
                BUFFER_BACKINGS.put(new Key(derived, BUFFER_QUEUE), new BufferBacking(base.root, derivedOffset));
            }
        }
    }

    private static BufferBacking getOrCreateBufferBacking(ByteBuffer bb) {
        synchronized (LOCK) {
            expungeLocked();
            BufferBacking existing = BUFFER_BACKINGS.get(new Key(bb, null));
            if (existing != null) {
                return existing;
            }
            BufferBacking created = new BufferBacking(new BufferRoot(), 0L);
            BUFFER_BACKINGS.put(new Key(bb, BUFFER_QUEUE), created);
            return created;
        }
    }

    private static String viewElementDescriptor(Object vh, Class<?> viewArrayClass) {
        if (viewArrayClass != null && viewArrayClass.isArray()) {
            Class<?> comp = viewArrayClass.getComponentType();
            if (comp != null) {
                return fieldDescriptor(comp);
            }
        }
        Class<?> varType = RewindVarHandleSupport.varType(vh);
        return varType != null ? fieldDescriptor(varType) : "";
    }

    /** After {@code VarHandle.withInvokeExactBehavior()} / {@code withInvokeBehavior()}: same location. */
    public static void registerDerivedHandle(Object source, Object derived) {
        if (source == null || derived == null || source == derived) {
            return;
        }
        Location loc = lookup(source);
        if (loc != null) {
            put(derived, loc);
        }
    }

    static Location lookup(Object vh) {
        if (vh == null) {
            return null;
        }
        synchronized (LOCK) {
            return REGISTRY.get(new Key(vh, null));
        }
    }

    private static void put(Object vh, Location loc) {
        synchronized (LOCK) {
            expungeLocked();
            REGISTRY.put(new Key(vh, QUEUE), loc);
        }
    }

    private static void expungeLocked() {
        java.lang.ref.Reference<?> r;
        while ((r = QUEUE.poll()) != null) {
            REGISTRY.remove(r);
            REPORTED_UNKNOWN.remove(r);
        }
        while ((r = BUFFER_QUEUE.poll()) != null) {
            BUFFER_BACKINGS.remove(r);
        }
    }

    /** Test-only. */
    static void resetForTest() {
        synchronized (LOCK) {
            REGISTRY.clear();
            REPORTED_UNKNOWN.clear();
            BUFFER_BACKINGS.clear();
        }
    }

    // ---------------------------------------------------------------------------------------------------------
    // Location resolution
    // ---------------------------------------------------------------------------------------------------------

    /** Resolved (target, fieldId, staleEligible) of one access; {@code target == null} means "no location". */
    static final class Resolved {
        final Object target;
        final String fieldId;
        final String descriptor;
        final boolean stale;
        final ByteOrder byteOrder;

        Resolved(Object target, String fieldId, String descriptor, boolean stale) {
            this(target, fieldId, descriptor, stale, null);
        }

        Resolved(Object target, String fieldId, String descriptor, boolean stale, ByteOrder byteOrder) {
            this.target = target;
            this.fieldId = fieldId;
            this.descriptor = descriptor != null ? descriptor : "";
            this.stale = stale;
            this.byteOrder = byteOrder;
        }
    }

    /**
     * @param c0 first coordinate when it is a reference (receiver / array), else null
     * @param c1 second coordinate, boxed (array index), else null
     */
    static Resolved resolve(Object vh, Object c0, Object c1, String sourceFile, int line) {
        Location loc = lookup(vh);
        int coordCount = RewindVarHandleSupport.coordinateCount(vh);
        if (loc != null) {
            switch (loc.kind) {
                case KIND_STATIC_FIELD: {
                    if ((coordCount >= 0 && coordCount != 0) || c0 != null || c1 != null) {
                        reportDegraded(vh, "unsupported_coordinates", sourceFile, line);
                        return new Resolved(null, null, "", false);
                    }
                    Class<?> declaring = loc.declaringClassRef != null ? loc.declaringClassRef.get() : null;
                    Object target = declaring != null ? declaring : loc.staticTarget;
                    return new Resolved(target, loc.fieldId, loc.descriptor, loc.staleEligible());
                }
                case KIND_INSTANCE_FIELD: {
                    if ((coordCount >= 0 && coordCount != 1) || c0 == null || c1 != null) {
                        if (c0 == null && coordCount == 1 && c1 == null) {
                            return new Resolved(null, null, "", false);
                        }
                        reportDegraded(vh, "unsupported_coordinates", sourceFile, line);
                        return new Resolved(null, null, "", false);
                    }
                    return new Resolved(c0, loc.fieldId, loc.descriptor, loc.staleEligible());
                }
                case KIND_ARRAY_ELEMENT: {
                    Integer index = arrayIndex(c1);
                    if (c0 == null && (coordCount < 0 || coordCount == 2) && index != null) {
                        return new Resolved(null, null, "", false);
                    }
                    if ((coordCount >= 0 && coordCount != 2)
                            || c0 == null || !c0.getClass().isArray() || index == null) {
                        reportDegraded(vh, "unsupported_coordinates", sourceFile, line);
                        return new Resolved(null, null, "", false);
                    }
                    return new Resolved(c0, arrayElementFieldId(index.intValue()), "", true);
                }
                case KIND_BYTE_ARRAY_VIEW: {
                    Integer offset = arrayIndex(c1);
                    if (c0 == null && (coordCount < 0 || coordCount == 2) && offset != null) {
                        return new Resolved(null, null, "", false);
                    }
                    if ((coordCount >= 0 && coordCount != 2)
                            || !(c0 instanceof byte[]) || offset == null || offset.intValue() < 0) {
                        reportDegraded(vh, "unsupported_coordinates", sourceFile, line);
                        return new Resolved(null, null, "", false);
                    }
                    return new Resolved(c0, "view#" + offset.intValue(), loc.descriptor, loc.staleEligible(), loc.byteOrder);
                }
                case KIND_BYTE_BUFFER_VIEW: {
                    Integer offset = arrayIndex(c1);
                    if (c0 == null && (coordCount < 0 || coordCount == 2) && offset != null) {
                        return new Resolved(null, null, "", false);
                    }
                    if ((coordCount >= 0 && coordCount != 2)
                            || !(c0 instanceof ByteBuffer) || offset == null || offset.intValue() < 0) {
                        reportDegraded(vh, "unsupported_coordinates", sourceFile, line);
                        return new Resolved(null, null, "", false);
                    }
                    return resolveByteBufferView((ByteBuffer) c0, offset.intValue(), loc);
                }
                default:
                    break;
            }
        }
        // Unknown handle: only 0-coordinate handles or single-reference-coordinate handles can safely key HB
        // edges without aliasing distinct offsets/indices; 2+ coordinates or primitive/null coordinate 0 must
        // not manufacture cross-location HB edges.
        if (coordCount == 0 && c0 == null && c1 == null) {
            reportUnknown(vh, sourceFile, line);
            return new Resolved(vh, "vh#" + RewindHooks.identityHashCode(vh), "", false);
        }
        if (coordCount == 1 && c0 != null && c1 == null
                && !RewindVarHandleSupport.isFirstCoordinatePrimitive(vh)) {
            reportUnknown(vh, sourceFile, line);
            return new Resolved(c0, "vh#" + RewindHooks.identityHashCode(vh), "", false);
        }
        if (coordCount < 0 && c1 == null) {
            reportUnknown(vh, sourceFile, line);
            Object target = c0 != null ? c0 : vh;
            return new Resolved(target, "vh#" + RewindHooks.identityHashCode(vh), "", false);
        }
        reportUnknown(vh, sourceFile, line);
        return new Resolved(null, null, "", false);
    }

    private static Resolved resolveByteBufferView(ByteBuffer bb, int offset, Location loc) {
        if (bb.hasArray()) {
            try {
                byte[] backing = bb.array();
                if (backing != null) {
                    long effectiveOffset = ((long) bb.arrayOffset()) + ((long) offset);
                    if (effectiveOffset < 0L) {
                        return new Resolved(null, null, "", false, null);
                    }
                    return new Resolved(
                            backing, "view#" + effectiveOffset, loc.descriptor, loc.staleEligible(), loc.byteOrder);
                }
            } catch (Throwable ignored) {
            }
        }
        BufferBacking backing = getOrCreateBufferBacking(bb);
        long effectiveOffset = backing.baseOffset + ((long) offset);
        if (effectiveOffset < 0L) {
            return new Resolved(null, null, "", false, null);
        }
        return new Resolved(
                backing.root, "view#" + effectiveOffset, loc.descriptor, loc.staleEligible(), loc.byteOrder);
    }

    /** Canonical FieldKey fieldId for array element {@code index} (shared with plain array stores). */
    static String arrayElementFieldId(int index) {
        return "[" + index + "]";
    }

    /** An int index coordinate as the access converts it ({@code asType} widening of byte/short/char). */
    static Integer arrayIndex(Object c1) {
        if (c1 instanceof Integer) {
            return (Integer) c1;
        }
        if (c1 instanceof Short || c1 instanceof Byte) {
            return ((Number) c1).intValue();
        }
        if (c1 instanceof Character) {
            return (int) ((Character) c1).charValue();
        }
        return null;
    }

    private static void reportUnknown(Object vh, String sourceFile, int line) {
        recordCoverageGapOnce(vh, sourceFile,
                "varhandle_unknown_location: handle not created by instrumented findVarHandle/"
                        + "findStaticVarHandle/unreflectVarHandle/arrayElementVarHandle/"
                        + "byteArrayViewVarHandle/byteBufferViewVarHandle (" + describe(vh)
                        + ") at " + RewindHooks.fileLoc(sourceFile, line)
                        + "; no stale-read substitution or cross-coordinate HB for it");
    }

    private static void reportDegraded(Object vh, String tag, String sourceFile, int line) {
        recordCoverageGapOnce(vh, sourceFile,
                "varhandle_" + tag + ": unsupported coordinates for handle (" + describe(vh)
                        + ") at " + RewindHooks.fileLoc(sourceFile, line)
                        + "; no stale-read substitution or cross-coordinate HB for it");
    }

    private static void recordCoverageGapOnce(Object vh, String sourceFile, String reason) {
        if (vh == null || !tracking()) {
            return;
        }
        synchronized (LOCK) {
            expungeLocked();
            if (REPORTED_UNKNOWN.put(new Key(vh, QUEUE), Boolean.TRUE) != null) {
                return;
            }
        }
        String where = sourceFile != null ? sourceFile : "unknown";
        RewindInstrumentationCoverage.record(where, RewindInstrumentationCoverage.KIND_DEGRADED, reason, null);
    }

    private static String describe(Object vh) {
        try {
            return String.valueOf(vh);
        } catch (Throwable t) {
            return vh.getClass().getName();
        }
    }

    // ---------------------------------------------------------------------------------------------------------
    // Hooks of the rewritten VarHandle access (only reached when tracking() was true at the call site)
    // ---------------------------------------------------------------------------------------------------------

    /**
     * Captures the original binding in {@link RewindStaticUndoLog} (or marks the shared loader for retirement)
     * before a mutating VarHandle operation executes, regardless of stale-read or race-detection settings.
     */
    public static void onBeforeWrite(Object vh) {
        if (!RewindStaticUndoLog.ACTIVE || vh == null) {
            return;
        }
        onBeforeWriteStaticUndo(vh);
    }

    public static void onBeforePreSuperWrite(String opName) {
        if (!RewindStaticUndoLog.ACTIVE) {
            return;
        }
        RewindStaticUndoLog.requireRetire("varhandle_pre_super_write:" + (opName != null ? opName : "unknown"));
    }

    /**
     * Conservatively requests loader retirement when converting a static {@code VarHandle} into a
     * mutating {@code MethodHandle} via {@code VarHandle.toMethodHandle(AccessMode)}.
     */
    public static void onToMethodHandle(Object vh, Object accessMode) {
        if (!RewindStaticUndoLog.ACTIVE || vh == null || accessMode == null) {
            return;
        }
        if (!RewindVarHandleSupport.isMutatingAccessMode(accessMode)
                || !RewindVarHandleSupport.isAccessModeSupported(vh, accessMode)) {
            return;
        }
        retireIfStaticHandle(vh, "varhandle_to_methodhandle");
    }

    /**
     * Conservatively requests loader retirement when invoking a mutating {@code MethodHandle} returned by
     * {@code MethodHandles.varHandleInvoker} or {@code MethodHandles.varHandleExactInvoker} on a static {@code VarHandle}.
     */
    public static void onVarHandleInvoker(Object vh, Object accessMode, Object methodType, boolean exact) {
        if (!RewindStaticUndoLog.ACTIVE || vh == null || accessMode == null) {
            return;
        }
        if (!RewindVarHandleSupport.isMutatingAccessMode(accessMode)
                || !RewindVarHandleSupport.isInvokerTypeCompatible(vh, accessMode, methodType, exact)) {
            return;
        }
        retireIfStaticHandle(vh, "varhandle_invoker");
    }

    private static void retireIfStaticHandle(Object vh, String reasonPrefix) {
        Location loc = lookup(vh);
        if (loc == null) {
            if (RewindVarHandleSupport.coordinateCount(vh) == 0) {
                RewindStaticUndoLog.requireRetire(reasonPrefix + "_unknown_static:" + describe(vh));
            }
            return;
        }
        if (loc.kind != KIND_STATIC_FIELD) {
            return;
        }
        String owner = loc.owner;
        if (owner == null || owner.isEmpty() || isStaticUndoSkippedOwner(owner)) {
            return;
        }
        RewindStaticUndoLog.requireRetire(reasonPrefix + ":" + owner + "." + loc.fieldName);
    }

    /** Whether a {@code VarHandle.compareAndExchange*} witness matches {@code expected} under JVM semantics. */
    public static boolean varHandleExchangeSucceeded(Object vh, Object witness, Object expected) {
        return RewindVarHandleSupport.varHandleExchangeSucceeded(vh, witness, expected);
    }

    /** Native-witness-aware {@code compareAndExchange*} check (N-JVM-07, N-JVM-04). */
    public static boolean varHandleExchangeSucceeded(
            Object vh, Object witness, Object preOpNative, Object expected) {
        return RewindVarHandleSupport.varHandleExchangeSucceeded(vh, witness, preOpNative, expected);
    }

    /** Normalizes a candidate value into {@code vh}'s underlying variable type (N-JVM-05). */
    public static Object normalizeValue(Object vh, Object value) {
        return RewindVarHandleSupport.normalizeVarHandleValue(vh, value);
    }

    /** Normalizes a witness into {@code vh}'s native type, rejecting lossy widening (N-JVM-05/07). */
    public static Object normalizeOldValue(Object vh, Object witness) {
        return RewindVarHandleSupport.normalizeWitnessValue(vh, witness);
    }

    /** Prefers a lossless witness over {@code preOpNative}, falling back to {@code preOpNative} when void/lossy. */
    public static Object resolveOldValue(Object vh, Object preOpNative, Object witness) {
        Object lossless = RewindVarHandleSupport.normalizeWitnessValue(vh, witness);
        if (lossless != RewindScheduler.UNKNOWN_OLD_VALUE) {
            return lossless;
        }
        return RewindVarHandleSupport.normalizeWitnessValue(vh, preOpNative);
    }

    /** Computes the post-operation value for an adapted or void-return VarHandle RMW (N-JVM-03/04/05). */
    public static Object computeUpdateNewValue(
            Object vh, String methodName, Object c0, Object c1, Object witness, Object operand) {
        return RewindVarHandleSupport.computeUpdateValue(vh, methodName, c0, c1, witness, operand);
    }

    /** Bitwise JVM {@code compareAndExchange} witness match for {@code float}. */
    public static boolean floatBitsEqual(float a, float b) {
        return Float.floatToRawIntBits(a) == Float.floatToRawIntBits(b);
    }

    /** Bitwise JVM {@code compareAndExchange} witness match for {@code double}. */
    public static boolean doubleBitsEqual(double a, double b) {
        return Double.doubleToRawLongBits(a) == Double.doubleToRawLongBits(b);
    }

    static boolean isStaticUndoSkippedOwner(String ownerInternal) {
        return ownerInternal.startsWith("java/")
                || ownerInternal.startsWith("javax/")
                || ownerInternal.startsWith("jdk/")
                || ownerInternal.startsWith("sun/")
                || ownerInternal.startsWith("com/sun/")
                || ownerInternal.startsWith("org/jacoco/")
                || ownerInternal.startsWith("dev/rewind/");
    }

    private static void onBeforeWriteStaticUndo(Object vh) {
        Location loc = lookup(vh);
        if (loc == null) {
            if (RewindVarHandleSupport.coordinateCount(vh) <= 0) {
                RewindStaticUndoLog.requireRetire("varhandle_unknown_static_write:" + describe(vh));
            }
            return;
        }
        if (loc.kind != KIND_STATIC_FIELD) {
            return;
        }
        String owner = loc.owner;
        if (owner == null || owner.isEmpty() || isStaticUndoSkippedOwner(owner)) {
            return;
        }
        if (!loc.resolvedDeclaring || loc.descriptor.isEmpty()) {
            RewindStaticUndoLog.requireRetire("varhandle_static_unresolved:" + owner + "." + loc.fieldName);
            return;
        }
        Class<?> declaring = loc.declaringClassRef != null ? loc.declaringClassRef.get() : null;
        int slotId = RewindStaticUndoLog.registerStaticField(
                owner, loc.fieldName, loc.descriptor, loc.fieldAccess, loc.ownerIsEnum);
        RewindStaticUndoLog.onBeforePutStatic(declaring, slotId);
    }

    /** Runtime guard of the target-aware VarHandle path: stale reads, race detection, or CTA (A1:BC-12). */
    public static boolean tracking() {
        return RewindHooks.STALE_READS_ACTIVE
                || RewindScheduler.isDetectRacesActive()
                || RewindScheduler.isDetectCheckThenActActive();
    }

    /** Scheduler on: weak-CAS injection is possible (args are boxed only then). */
    public static boolean armed() {
        return RewindScheduler.isActive();
    }

    /**
     * The value a {@code set*} is about to overwrite, read without a program-visible signature-polymorphic call,
     * or {@link RewindScheduler#UNKNOWN_OLD_VALUE}.
     */
    public static Object captureOld(Object vh, Object c0, Object c1) {
        if (!RewindHooks.STALE_READS_ACTIVE || !RewindScheduler.isActive() || vh == null) {
            return RewindScheduler.UNKNOWN_OLD_VALUE;
        }
        return readPlain(vh, c0, c1);
    }

    /** Captures the native underlying value whenever VarHandle tracking is active (used for lossy/void exchanges). */
    public static Object captureNative(Object vh, Object c0, Object c1) {
        if (!tracking() || !RewindScheduler.isActive() || vh == null) {
            return RewindScheduler.UNKNOWN_OLD_VALUE;
        }
        return readPlain(vh, c0, c1);
    }

    /** Reads {@code vh}'s underlying location in its native type, or {@link RewindScheduler#UNKNOWN_OLD_VALUE}. */
    public static Object readPlain(Object vh, Object c0, Object c1) {
        if (vh == null) {
            return RewindScheduler.UNKNOWN_OLD_VALUE;
        }
        Location loc = lookup(vh);
        if (loc == null || !loc.staleEligible()) {
            return RewindScheduler.UNKNOWN_OLD_VALUE;
        }
        switch (loc.kind) {
            case KIND_ARRAY_ELEMENT: {
                Integer index = arrayIndex(c1);
                if (c0 == null || index == null) {
                    return RewindScheduler.UNKNOWN_OLD_VALUE;
                }
                try {
                    return java.lang.reflect.Array.get(c0, index);
                } catch (Throwable t) {
                    return RewindScheduler.UNKNOWN_OLD_VALUE;
                }
            }
            case KIND_BYTE_ARRAY_VIEW:
            case KIND_BYTE_BUFFER_VIEW: {
                Integer offset = arrayIndex(c1);
                if (c0 == null || offset == null || offset.intValue() < 0) {
                    return RewindScheduler.UNKNOWN_OLD_VALUE;
                }
                return RewindVarHandleSupport.readPlain(vh, new Object[] {c0, offset});
            }
            case KIND_INSTANCE_FIELD:
                if (c0 == null) {
                    return RewindScheduler.UNKNOWN_OLD_VALUE;
                }
                return RewindVarHandleSupport.readPlain(vh, new Object[] {c0});
            case KIND_STATIC_FIELD:
                return RewindVarHandleSupport.readPlain(vh, new Object[0]);
            default:
                return RewindScheduler.UNKNOWN_OLD_VALUE;
        }
    }

    private static boolean isPlainAccessModeName(String methodName, boolean establishHb) {
        if (establishHb) {
            return false;
        }
        if (methodName == null || methodName.isEmpty()) {
            return true;
        }
        return !methodName.endsWith("Opaque") && !methodName.startsWith("weakCompareAndSet");
    }

    private static boolean isOpaqueReadModeName(String methodName) {
        return "getOpaque".equals(methodName);
    }

    public static void varHandleRecordWrite(
            Object vh, Object c0, Object c1, Object oldVal, Object newVal, String methodName,
            boolean establishHb, String sourceFile, int line) {
        String opName = (methodName != null && !methodName.isEmpty()) ? methodName : "set";
        Object checkTarget = c0 != null ? c0 : vh;
        boolean detectRaces = RewindScheduler.isDetectRacesActive();
        boolean isPlain = isPlainAccessModeName(opName, establishHb);
        if ((RewindHooks.STALE_READS_ACTIVE
                || detectRaces
                || RewindScheduler.isDetectCheckThenActActive())
                && RewindScheduler.isActive() && vh != null) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                Resolved r = resolve(vh, c0, c1, sourceFile, line);
                if (r.target != null) {
                    if (c0 instanceof ByteBuffer) {
                        checkTarget = r.target;
                    }
                    sched.recordWeakWrite(r.target, r.fieldId, r.descriptor, oldVal, newVal, opName, establishHb,
                            RewindHooks.resolveLoc(sourceFile, line), r.stale, isPlain, r.byteOrder);
                }
            }
        }
        RewindHooks.onAtomicTarget(checkTarget, VARHANDLE_OWNER, opName, sourceFile, line);
    }

    public static Object varHandleMaybeStaleObject(
            Object vh, Object c0, Object c1, Object actualVal, boolean establishHb, String sourceFile, int line) {
        return varHandleMaybeStaleObject(
                vh, c0, c1, actualVal, establishHb ? "getVolatile" : "get", establishHb, sourceFile, line);
    }

    public static Object varHandleMaybeStaleObject(
            Object vh, Object c0, Object c1, Object actualVal, String methodName,
            boolean establishHb, String sourceFile, int line) {
        return varHandleMaybeStaleObject(
                vh, c0, c1, actualVal, methodName, establishHb, sourceFile, line, Object.class);
    }

    public static Object varHandleMaybeStaleObject(
            Object vh, Object c0, Object c1, Object actualVal, String methodName,
            boolean establishHb, String sourceFile, int line, Class<?> readerType) {
        String opName = (methodName != null && !methodName.isEmpty())
                ? methodName
                : (establishHb ? "getVolatile" : "get");
        Object checkTarget = c0 != null ? c0 : vh;
        Object res = actualVal;
        boolean detectRaces = RewindScheduler.isDetectRacesActive();
        boolean isPlain = isPlainAccessModeName(opName, establishHb);
        if ((RewindHooks.STALE_READS_ACTIVE
                || ((establishHb || isPlain) && detectRaces)
                || (establishHb && RewindScheduler.isDetectCheckThenActActive()))
                && RewindScheduler.isActive() && vh != null) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                Resolved r = resolve(vh, c0, c1, sourceFile, line);
                if (r.target != null) {
                    if (c0 instanceof ByteBuffer) {
                        checkTarget = r.target;
                    }
                    boolean allowStale = r.stale && !isOpaqueReadModeName(opName)
                            && actualVal != RewindScheduler.UNKNOWN_OLD_VALUE;
                    res = sched.maybeStaleWeakRead(
                            r.target, r.fieldId, r.descriptor, actualVal, opName, establishHb,
                            RewindHooks.resolveLoc(sourceFile, line), allowStale, isPlain, r.byteOrder,
                            readerType);
                }
            }
        }
        RewindHooks.onAtomicTarget(checkTarget, VARHANDLE_OWNER, opName, sourceFile, line);
        return res;
    }

    public static Object coerceReturnValue(Class<?> retType, Object candidate, Object fallback) {
        if (retType == void.class) {
            return null;
        }
        Object coerced = RewindScheduler.coerceVarHandleReadValue(retType, candidate);
        return coerced != RewindScheduler.UNKNOWN_OLD_VALUE ? coerced : fallback;
    }

    public static int varHandleMaybeStaleInt(
            Object vh, Object c0, Object c1, int actualVal, boolean establishHb, String sourceFile, int line) {
        return varHandleMaybeStaleInt(
                vh, c0, c1, actualVal, establishHb ? "getVolatile" : "get", establishHb, sourceFile, line);
    }

    public static int varHandleMaybeStaleInt(
            Object vh, Object c0, Object c1, int actualVal, String methodName,
            boolean establishHb, String sourceFile, int line) {
        Object res = varHandleMaybeStaleObject(
                vh, c0, c1, Integer.valueOf(actualVal), methodName, establishHb, sourceFile, line, int.class);
        return ((Integer) coerceReturnValue(int.class, res, Integer.valueOf(actualVal))).intValue();
    }

    public static long varHandleMaybeStaleLong(
            Object vh, Object c0, Object c1, long actualVal, boolean establishHb, String sourceFile, int line) {
        return varHandleMaybeStaleLong(
                vh, c0, c1, actualVal, establishHb ? "getVolatile" : "get", establishHb, sourceFile, line);
    }

    public static long varHandleMaybeStaleLong(
            Object vh, Object c0, Object c1, long actualVal, String methodName,
            boolean establishHb, String sourceFile, int line) {
        Object res = varHandleMaybeStaleObject(
                vh, c0, c1, Long.valueOf(actualVal), methodName, establishHb, sourceFile, line, long.class);
        return ((Long) coerceReturnValue(long.class, res, Long.valueOf(actualVal))).longValue();
    }

    public static boolean varHandleMaybeStaleBoolean(
            Object vh, Object c0, Object c1, boolean actualVal, boolean establishHb, String sourceFile, int line) {
        return varHandleMaybeStaleBoolean(
                vh, c0, c1, actualVal, establishHb ? "getVolatile" : "get", establishHb, sourceFile, line);
    }

    public static boolean varHandleMaybeStaleBoolean(
            Object vh, Object c0, Object c1, boolean actualVal, String methodName,
            boolean establishHb, String sourceFile, int line) {
        Object res = varHandleMaybeStaleObject(
                vh, c0, c1, Boolean.valueOf(actualVal), methodName, establishHb, sourceFile, line, boolean.class);
        return ((Boolean) coerceReturnValue(boolean.class, res, Boolean.valueOf(actualVal))).booleanValue();
    }

    public static byte varHandleMaybeStaleByte(
            Object vh, Object c0, Object c1, byte actualVal, boolean establishHb, String sourceFile, int line) {
        return varHandleMaybeStaleByte(
                vh, c0, c1, actualVal, establishHb ? "getVolatile" : "get", establishHb, sourceFile, line);
    }

    public static byte varHandleMaybeStaleByte(
            Object vh, Object c0, Object c1, byte actualVal, String methodName,
            boolean establishHb, String sourceFile, int line) {
        Object res = varHandleMaybeStaleObject(
                vh, c0, c1, Byte.valueOf(actualVal), methodName, establishHb, sourceFile, line, byte.class);
        return ((Byte) coerceReturnValue(byte.class, res, Byte.valueOf(actualVal))).byteValue();
    }

    public static short varHandleMaybeStaleShort(
            Object vh, Object c0, Object c1, short actualVal, boolean establishHb, String sourceFile, int line) {
        return varHandleMaybeStaleShort(
                vh, c0, c1, actualVal, establishHb ? "getVolatile" : "get", establishHb, sourceFile, line);
    }

    public static short varHandleMaybeStaleShort(
            Object vh, Object c0, Object c1, short actualVal, String methodName,
            boolean establishHb, String sourceFile, int line) {
        Object res = varHandleMaybeStaleObject(
                vh, c0, c1, Short.valueOf(actualVal), methodName, establishHb, sourceFile, line, short.class);
        return ((Short) coerceReturnValue(short.class, res, Short.valueOf(actualVal))).shortValue();
    }

    public static char varHandleMaybeStaleChar(
            Object vh, Object c0, Object c1, char actualVal, boolean establishHb, String sourceFile, int line) {
        return varHandleMaybeStaleChar(
                vh, c0, c1, actualVal, establishHb ? "getVolatile" : "get", establishHb, sourceFile, line);
    }

    public static char varHandleMaybeStaleChar(
            Object vh, Object c0, Object c1, char actualVal, String methodName,
            boolean establishHb, String sourceFile, int line) {
        Object res = varHandleMaybeStaleObject(
                vh, c0, c1, Character.valueOf(actualVal), methodName, establishHb, sourceFile, line, char.class);
        return ((Character) coerceReturnValue(char.class, res, Character.valueOf(actualVal))).charValue();
    }

    public static float varHandleMaybeStaleFloat(
            Object vh, Object c0, Object c1, float actualVal, boolean establishHb, String sourceFile, int line) {
        return varHandleMaybeStaleFloat(
                vh, c0, c1, actualVal, establishHb ? "getVolatile" : "get", establishHb, sourceFile, line);
    }

    public static float varHandleMaybeStaleFloat(
            Object vh, Object c0, Object c1, float actualVal, String methodName,
            boolean establishHb, String sourceFile, int line) {
        Object res = varHandleMaybeStaleObject(
                vh, c0, c1, Float.valueOf(actualVal), methodName, establishHb, sourceFile, line, float.class);
        return ((Float) coerceReturnValue(float.class, res, Float.valueOf(actualVal))).floatValue();
    }

    public static double varHandleMaybeStaleDouble(
            Object vh, Object c0, Object c1, double actualVal, boolean establishHb, String sourceFile, int line) {
        return varHandleMaybeStaleDouble(
                vh, c0, c1, actualVal, establishHb ? "getVolatile" : "get", establishHb, sourceFile, line);
    }

    public static double varHandleMaybeStaleDouble(
            Object vh, Object c0, Object c1, double actualVal, String methodName,
            boolean establishHb, String sourceFile, int line) {
        Object res = varHandleMaybeStaleObject(
                vh, c0, c1, Double.valueOf(actualVal), methodName, establishHb, sourceFile, line, double.class);
        return ((Double) coerceReturnValue(double.class, res, Double.valueOf(actualVal))).doubleValue();
    }

    // ---------------------------------------------------------------------------------------------------------
    // Weak CAS spurious-failure injection (A1:BC-13)
    // ---------------------------------------------------------------------------------------------------------

    /**
     * Whether a spurious failure may replace this weak CAS: only when the real operation would not throw
     * (receiver/coordinates/index/access mode/types valid). Otherwise the real access must run and throw.
     *
     * @param receiver the VarHandle or the atomic object
     * @param args     every call argument, boxed (coordinates, expected, new value)
     */
    public static boolean weakCasLegal(Object receiver, Object[] args, String owner, String name, String descriptor) {
        if (receiver == null || args == null) {
            return false;
        }
        try {
            if (VARHANDLE_OWNER.equals(owner)) {
                // Only field / array-element handles: their failure modes are fully checked below. View and
                // memory-segment handles add others (alignment, bounds of the backing buffer, liveness).
                Location loc = lookup(receiver);
                return loc != null
                        && (loc.kind == KIND_INSTANCE_FIELD
                                || loc.kind == KIND_STATIC_FIELD
                                || loc.kind == KIND_ARRAY_ELEMENT)
                        && RewindVarHandleSupport.weakCasLegal(receiver, args, name, descriptor);
            }
            return atomicWeakCasLegal(receiver, args);
        } catch (Throwable t) {
            return false;
        }
    }

    static boolean atomicWeakCasLegal(Object receiver, Object[] args) {
        String cn = receiver.getClass().getName();
        // Subclasses or custom updater implementations run user code; never second-guess them.
        if (!cn.startsWith("java.util.concurrent.atomic.")) {
            return false;
        }
        if (receiver instanceof AtomicIntegerArray) {
            return inBounds(args, ((AtomicIntegerArray) receiver).length());
        }
        if (receiver instanceof AtomicLongArray) {
            return inBounds(args, ((AtomicLongArray) receiver).length());
        }
        if (receiver instanceof AtomicReferenceArray) {
            return inBounds(args, ((AtomicReferenceArray<?>) receiver).length());
        }
        try {
            if (receiver instanceof AtomicIntegerFieldUpdater) {
                if (args.length < 1) {
                    return false;
                }
                @SuppressWarnings("unchecked")
                AtomicIntegerFieldUpdater<Object> u = (AtomicIntegerFieldUpdater<Object>) receiver;
                u.get(args[0]); // the same receiver access check the CAS performs
                return true;
            }
            if (receiver instanceof AtomicLongFieldUpdater) {
                if (args.length < 1) {
                    return false;
                }
                @SuppressWarnings("unchecked")
                AtomicLongFieldUpdater<Object> u = (AtomicLongFieldUpdater<Object>) receiver;
                u.get(args[0]);
                return true;
            }
            if (receiver instanceof AtomicReferenceFieldUpdater) {
                if (args.length < 3) {
                    return false;
                }
                @SuppressWarnings("unchecked")
                AtomicReferenceFieldUpdater<Object, Object> u = (AtomicReferenceFieldUpdater<Object, Object>) receiver;
                // A fresh expected value can never match: a side-effect-free CAS that performs the receiver and
                // new-value type checks of the real one.
                u.compareAndSet(args[0], new Object(), args[2]);
                return true;
            }
        } catch (Throwable t) {
            return false;
        }
        // AtomicInteger/Long/Boolean/Reference, AtomicStamped/MarkableReference: only the receiver can be invalid.
        return true;
    }

    private static boolean inBounds(Object[] args, int length) {
        if (args.length < 1 || !(args[0] instanceof Integer)) {
            return false;
        }
        int i = (Integer) args[0];
        return i >= 0 && i < length;
    }

    /** The scheduling point of a weak CAS whose failure may not be injected (same as the injection probe's). */
    public static void weakCasAccess(String owner, String methodName, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) {
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            return;
        }
        String prefix = (owner != null && owner.contains("VarHandle")) ? "varhandle." : "atomic.";
        sched.onWeakMemOpAccess(prefix, owner, methodName, RewindHooks.resolveLoc(sourceFile, line));
    }
}
