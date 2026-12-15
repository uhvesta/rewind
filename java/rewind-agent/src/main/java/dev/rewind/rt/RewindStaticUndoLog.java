package dev.rewind.rt;

import java.io.FileDescriptor;
import java.io.FileOutputStream;
import java.io.PrintStream;
import java.lang.invoke.MethodHandle;
import java.lang.invoke.MethodHandles;
import java.lang.invoke.MethodType;
import java.lang.reflect.Field;
import java.lang.reflect.Modifier;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.HashSet;
import java.util.Map;
import java.util.Set;
import java.util.WeakHashMap;
import java.util.concurrent.ConcurrentHashMap;

/**
 * Epoch-stamped write barrier for PUTSTATIC on user classes.
 * Records only the first write to each static field per epoch and rolls back
 * dirtied fields in sub-25-microsecond time between warm-daemon runs.
 * Zero external dependencies (java.base only).
 *
 * <p>Soundness (F-RTSOUND-06): only the static binding is restored, never the contents of the object it
 * points to. A static whose declared type is not known to be immutable (any array, any collection, any user
 * type) can carry state into the next run, so registering one marks the log unsafe and
 * {@link #rollbackEpoch()} returns {@code false}, which makes the runner retire the shared loader. The unsafe
 * flag is sticky for the JVM: a new loader generation is not guaranteed to re-register its fields (the
 * transformer skips registration on bytecode-cache hits), so clearing it per generation would be unsound.
 */
public final class RewindStaticUndoLog {

    public static volatile boolean ACTIVE = false;
    private static volatile int currentEpoch = 0;

    private static final int ACCESS_PRIVATE = 0x0002;
    private static final int ACCESS_STATIC = 0x0008;
    private static final int ACCESS_FINAL = 0x0010;
    private static final int ACCESS_TRANSIENT = 0x0080;
    static final int ACCESS_SYNTHETIC = 0x1000;

    private static final Object LOG_LOCK = new Object();
    private static final ConcurrentHashMap<String, Integer> SLOT_BY_KEY = new ConcurrentHashMap<>();
    private static final Set<String> UNSAFE_CLASSES =
            Collections.newSetFromMap(new ConcurrentHashMap<String, Boolean>());

    /**
     * Reference types whose instances are immutable, or stateless by contract, so restoring the static
     * binding restores everything a later run can observe through the field. Descriptor form.
     *
     * <p>JVM-05: Keep only genuinely final immutable JDK value types; mutable or non-final/extensible types
     * (loggers, BigInteger, BigDecimal, Charset, ZoneId, DateTimeFormatter, MethodHandle/VarHandle,
     * FieldUpdaters, etc.) must retire the shared loader instead of leaking state across runs.
     */
    private static final Set<String> IMMUTABLE_REFERENCE_DESCRIPTORS = new HashSet<>(Arrays.asList(
            "Ljava/lang/String;",
            "Ljava/lang/Boolean;",
            "Ljava/lang/Byte;",
            "Ljava/lang/Character;",
            "Ljava/lang/Short;",
            "Ljava/lang/Integer;",
            "Ljava/lang/Long;",
            "Ljava/lang/Float;",
            "Ljava/lang/Double;",
            "Ljava/lang/Void;",
            "Ljava/lang/Class;",
            "Ljava/time/Instant;",
            "Ljava/time/Duration;",
            "Ljava/time/Period;",
            "Ljava/time/LocalDate;",
            "Ljava/time/LocalTime;",
            "Ljava/time/LocalDateTime;",
            "Ljava/time/OffsetDateTime;",
            "Ljava/time/OffsetTime;",
            "Ljava/time/ZonedDateTime;",
            "Ljava/time/ZoneOffset;",
            "Ljava/time/Year;",
            "Ljava/time/YearMonth;",
            "Ljava/time/MonthDay;",
            "Ljava/time/DayOfWeek;",
            "Ljava/time/Month;",
            "Ljava/util/UUID;",
            "Ljava/util/Locale;",
            "Ljava/util/regex/Pattern;"));

    private static final ThreadLocal<ArrayList<Object>> ACTIVE_CLINITS =
            new ThreadLocal<>();
    private static final Map<Class<?>, Boolean> INITIALIZED_CLASSES = new WeakHashMap<>();

    private static volatile SlotEntry[] slots = new SlotEntry[256];
    private static int slotCount = 0;

    private static UndoRecord[] dirtySlots = new UndoRecord[128];
    private static int dirtyCount = 0;

    private static boolean epochRollbackFailed = false;
    private static String epochFailureReason = null;
    private static volatile boolean lastRollbackClean = true;
    private static volatile long lastRollbackNanos = 0L;
    private static volatile boolean hasUnsafeClassFlag = false;
    private static volatile String unsafeReason = null;
    private static String pendingRetireReason = null;
    private static volatile String retireReason = null;
    private static volatile int retiredGenerations = 0;
    private static boolean retireNoticePrinted = false;

    static final class SlotEntry {
        final int slotId;
        final String ownerInternalName;
        final String fieldName;
        final String descriptor;
        final char kind;

        /** Resolved against {@link #cachedOwnerClass}; replaced when a different class (loader) writes. */
        volatile Field cachedField;
        volatile Class<?> cachedOwnerClass;
        volatile Class<?> cachedSymbolicClass;
        int recordedEpoch = -1;
        /** Owner class whose first write was recorded in {@link #recordedEpoch}; cleared after rollback. */
        Class<?> recordedOwnerClass;

        SlotEntry(int slotId, String ownerInternalName, String fieldName, String descriptor) {
            this.slotId = slotId;
            this.ownerInternalName = ownerInternalName;
            this.fieldName = fieldName;
            this.descriptor = descriptor;
            this.kind = parseKind(descriptor);
        }

        private static char parseKind(String desc) {
            if (desc == null || desc.isEmpty()) {
                return 'L';
            }
            char c = desc.charAt(0);
            switch (c) {
                case 'Z':
                case 'B':
                case 'C':
                case 'S':
                case 'I':
                case 'J':
                case 'F':
                case 'D':
                    return c;
                default:
                    return 'L';
            }
        }
    }

    /** One recorded pre-epoch value, bound to the exact {@link Field} (and so class and loader) it was read from. */
    static final class UndoRecord {
        final SlotEntry slot;
        final Field field;
        final char kind;

        boolean origZ;
        byte origB;
        char origC;
        short origS;
        int origI;
        long origJ;
        float origF;
        double origD;
        Object origL;

        UndoRecord(SlotEntry slot, Field field) {
            this.slot = slot;
            this.field = field;
            this.kind = slot.kind;
        }
    }

    private RewindStaticUndoLog() {
    }

    private static String normalizeOwner(String ownerInternalName) {
        if (ownerInternalName == null) {
            return "";
        }
        return ownerInternalName.replace('.', '/');
    }

    public static int registerStaticField(String ownerInternalName, String fieldName, String descriptor) {
        String normOwner = normalizeOwner(ownerInternalName);
        String safeName = fieldName != null ? fieldName : "";
        String safeDesc = (descriptor != null && !descriptor.isEmpty()) ? descriptor : "Ljava/lang/Object;";
        classifyStaticField(normOwner, safeName, safeDesc);
        return registerStaticFieldSlot(normOwner, safeName, safeDesc);
    }

    public static int registerStaticField(
            String ownerInternalName,
            String fieldName,
            String descriptor,
            int fieldAccess,
            boolean ownerIsEnum) {
        String normOwner = normalizeOwner(ownerInternalName);
        String safeName = fieldName != null ? fieldName : "";
        String safeDesc = (descriptor != null && !descriptor.isEmpty()) ? descriptor : "Ljava/lang/Object;";
        classifyStaticField(normOwner, safeName, safeDesc, fieldAccess, ownerIsEnum);
        return registerStaticFieldSlot(normOwner, safeName, safeDesc);
    }

    private static int registerStaticFieldSlot(String normOwner, String safeName, String safeDesc) {
        String key = normOwner + "\u0000" + safeName + "\u0000" + safeDesc;
        Integer existing = SLOT_BY_KEY.get(key);
        if (existing != null) {
            return existing.intValue();
        }
        synchronized (LOG_LOCK) {
            existing = SLOT_BY_KEY.get(key);
            if (existing != null) {
                return existing.intValue();
            }
            int id = slotCount++;
            SlotEntry entry = new SlotEntry(id, normOwner, safeName, safeDesc);
            SlotEntry[] arr = slots;
            if (id >= arr.length) {
                SlotEntry[] grown = Arrays.copyOf(arr, arr.length * 2);
                grown[id] = entry;
                slots = grown;
            } else {
                arr[id] = entry;
            }
            SLOT_BY_KEY.put(key, Integer.valueOf(id));
            return id;
        }
    }

    /**
     * Marks the log unsafe (sticky) when a static of the given declared type may hold state that restoring the
     * binding cannot undo. Safe to call for every static field of a class loaded by the shared loader, including
     * fields only assigned in {@code <clinit>}; allocates no slot.
     */
    public static void classifyStaticField(String ownerInternalName, String fieldName, String descriptor) {
        String normOwner = normalizeOwner(ownerInternalName);
        String safeName = fieldName != null ? fieldName : "";
        String desc = (descriptor != null && !descriptor.isEmpty()) ? descriptor : "Ljava/lang/Object;";
        if (isKnownImmutableDescriptor(desc)) {
            return;
        }
        if (isSyntheticEnumValuesArray(safeName, desc)) {
            Class<?> loaded = loadClassWithoutInit(normOwner);
            if (loaded != null) {
                classifyLoadedEnumValuesField(normOwner, safeName, desc, loaded);
                return;
            }
            if (("[L" + normOwner + ";").equals(desc)) {
                return;
            }
        }
        markUnsafe(normOwner, normOwner.replace('/', '.') + "." + safeName + " " + desc
                + " is not known to be immutable");
    }

    /**
     * Classifies a static field using its actual classfile access flags and enum provenance so user-declared
     * fields named {@code $VALUES}, {@code $SwitchMap$*}, or {@code $jacocoData} are not mistakenly exempted.
     */
    public static void classifyStaticField(
            String ownerInternalName,
            String fieldName,
            String descriptor,
            int fieldAccess,
            boolean ownerIsEnum) {
        String normOwner = normalizeOwner(ownerInternalName);
        String safeName = fieldName != null ? fieldName : "";
        String desc = (descriptor != null && !descriptor.isEmpty()) ? descriptor : "Ljava/lang/Object;";
        if (isKnownImmutableDescriptor(desc)) {
            return;
        }
        if (isVerifiedSyntheticStaticField(normOwner, safeName, desc, fieldAccess, ownerIsEnum)) {
            return;
        }
        markUnsafe(normOwner, normOwner.replace('/', '.') + "." + safeName + " " + desc
                + " is not known to be immutable");
    }

    private static boolean isVerifiedSyntheticStaticField(
            String normOwner,
            String fieldName,
            String descriptor,
            int fieldAccess,
            boolean ownerIsEnum) {
        boolean isSynthetic = (fieldAccess & ACCESS_SYNTHETIC) != 0;
        boolean isFinal = (fieldAccess & ACCESS_FINAL) != 0;
        if ("$assertionsDisabled".equals(fieldName) && "Z".equals(descriptor)) {
            return isSynthetic && isFinal;
        }
        if (isSyntheticEnumValuesArray(fieldName, descriptor)) {
            boolean ownEnumArray = !normOwner.isEmpty() && ("[L" + normOwner + ";").equals(descriptor);
            return ownEnumArray && ownerIsEnum && isFinal;
        }
        if (isSyntheticSwitchMapArray(fieldName, descriptor)) {
            if (fieldName.startsWith("$SwitchMap$")) {
                return isSynthetic && isFinal;
            }
            return isSynthetic && (isFinal || (fieldAccess & ACCESS_PRIVATE) != 0);
        }
        if (isJacocoDataArray(fieldName, descriptor)) {
            return isSynthetic && (isFinal
                    || (fieldAccess & (ACCESS_PRIVATE | ACCESS_TRANSIENT))
                    == (ACCESS_PRIVATE | ACCESS_TRANSIENT));
        }
        return false;
    }

    private static Class<?> loadClassWithoutInit(String normOwner) {
        if (normOwner == null || normOwner.isEmpty()) {
            return null;
        }
        String dotted = normOwner.replace('/', '.');
        ClassLoader tccl = Thread.currentThread().getContextClassLoader();
        if (tccl != null) {
            try {
                return Class.forName(dotted, false, tccl);
            } catch (ClassNotFoundException | LinkageError ignored) {
            }
        }
        ClassLoader ownLoader = RewindStaticUndoLog.class.getClassLoader();
        if (ownLoader != null && ownLoader != tccl) {
            try {
                return Class.forName(dotted, false, ownLoader);
            } catch (ClassNotFoundException | LinkageError ignored) {
            }
        }
        try {
            return Class.forName(dotted, false, ClassLoader.getSystemClassLoader());
        } catch (ClassNotFoundException | LinkageError ignored) {
            return null;
        }
    }

    private static void classifyLoadedEnumValuesField(
            String normOwner,
            String fieldName,
            String descriptor,
            Class<?> loaded) {
        Field f = findStaticFieldInHierarchy(loaded, fieldName, descriptor, null);
        int access = f != null
                ? (f.getModifiers() | (f.isSynthetic() ? ACCESS_SYNTHETIC : 0))
                : 0;
        classifyStaticField(normOwner, fieldName, descriptor, access, loaded.isEnum());
    }

    private static boolean isSyntheticEnumValuesArray(String fieldName, String descriptor) {
        return ("$VALUES".equals(fieldName) || "ENUM$VALUES".equals(fieldName))
                && descriptor != null
                && descriptor.startsWith("[L");
    }

    private static boolean isSyntheticSwitchMapArray(String fieldName, String descriptor) {
        return fieldName != null
                && (fieldName.startsWith("$SwitchMap$") || fieldName.startsWith("$SWITCH_TABLE$"))
                && "[I".equals(descriptor);
    }

    private static boolean isJacocoDataArray(String fieldName, String descriptor) {
        return "$jacocoData".equals(fieldName) && "[Z".equals(descriptor);
    }

    /** Primitives and allow-listed immutable reference types only; every array is mutable. */
    public static boolean isKnownImmutableDescriptor(String descriptor) {
        if (descriptor == null || descriptor.isEmpty()) {
            return false;
        }
        if (descriptor.length() == 1) {
            return "ZBCSIJFD".indexOf(descriptor.charAt(0)) >= 0;
        }
        return IMMUTABLE_REFERENCE_DESCRIPTORS.contains(descriptor);
    }

    /** Marks {@code owner}'s {@code <clinit>} active on the current thread so helper PUTSTATIC writes skip undo logging. */
    public static void enterClinit(Class<?> owner) {
        if (owner == null) {
            return;
        }
        pushActiveClinitToken(owner);
    }

    /** Fallback for {@code <clinit>} in classfiles older than Java 5 (no class-constant {@code ldc}). */
    public static void enterClinitName(String ownerInternalName) {
        if (ownerInternalName == null || ownerInternalName.isEmpty()) {
            return;
        }
        pushActiveClinitToken(normalizeOwner(ownerInternalName));
    }

    private static void pushActiveClinitToken(Object token) {
        ArrayList<Object> stack = ACTIVE_CLINITS.get();
        if (stack == null) {
            stack = new ArrayList<>(4);
            ACTIVE_CLINITS.set(stack);
        }
        stack.add(token);
    }

    /** Balances {@link #enterClinit(Class)} on normal {@code <clinit>} completion. */
    public static void exitClinit(Class<?> owner) {
        if (owner == null) {
            return;
        }
        synchronized (LOG_LOCK) {
            INITIALIZED_CLASSES.put(owner, Boolean.TRUE);
        }
        popActiveClinitToken(owner);
    }

    /** Balances {@link #enterClinitName(String)} on normal {@code <clinit>} completion. */
    public static void exitClinitName(String ownerInternalName) {
        if (ownerInternalName == null || ownerInternalName.isEmpty()) {
            return;
        }
        popActiveClinitToken(normalizeOwner(ownerInternalName));
    }

    private static void popActiveClinitToken(Object token) {
        ArrayList<Object> stack = ACTIVE_CLINITS.get();
        if (stack == null) {
            return;
        }
        for (int i = stack.size() - 1; i >= 0; i--) {
            if (token.equals(stack.get(i))) {
                stack.remove(i);
                break;
            }
        }
        if (stack.isEmpty()) {
            ACTIVE_CLINITS.remove();
        }
    }

    /**
     * Marks the shared loader for retirement when {@code <clinit>} exits exceptionally so a poisoned class in
     * {@code owner}'s classloader never causes {@link NoClassDefFoundError} on subsequent warm runs, then
     * balances {@link #enterClinit(Class)}.
     */
    public static void exitClinitExceptionally(Class<?> owner) {
        try {
            String ownerName = owner != null ? owner.getName() : "<unknown>";
            requireRetire("clinit_failed:" + ownerName);
        } finally {
            exitClinit(owner);
        }
    }

    /** Exceptional exit counterpart to {@link #enterClinitName(String)}. */
    public static void exitClinitNameExceptionally(String ownerInternalName) {
        try {
            String ownerName = (ownerInternalName != null && !ownerInternalName.isEmpty())
                    ? ownerInternalName.replace('/', '.')
                    : "<unknown>";
            requireRetire("clinit_failed:" + ownerName);
        } finally {
            exitClinitName(ownerInternalName);
        }
    }

    /** Whether the current thread is executing inside an instrumented {@code <clinit>}. */
    public static boolean isClinitActive() {
        ArrayList<Object> stack = ACTIVE_CLINITS.get();
        return stack != null && !stack.isEmpty();
    }

    private static Object currentActiveClinitToken() {
        ArrayList<Object> stack = ACTIVE_CLINITS.get();
        if (stack == null || stack.isEmpty()) {
            return null;
        }
        return stack.get(stack.size() - 1);
    }

    private static String activeClinitDisplayName(Object token) {
        if (token instanceof Class<?>) {
            return ((Class<?>) token).getName();
        }
        return token != null ? token.toString().replace('/', '.') : "<unknown>";
    }

    private static boolean isSameClinitTarget(Object token, Class<?> targetClass) {
        if (token == null || targetClass == null) {
            return false;
        }
        if (token instanceof Class<?>) {
            return token == targetClass;
        }
        return token.equals(normalizeOwner(targetClass.getName()));
    }

    private static final MethodHandle STATIC_SETTER_WRAP_HOOK = resolveStaticSetterWrapHook(
            "onBeforeStaticSetterMethodHandle",
            MethodType.methodType(void.class, Class.class, String.class, String.class));
    private static final MethodHandle STATIC_SETTER_NAME_WRAP_HOOK = resolveStaticSetterWrapHook(
            "onBeforeStaticSetterMethodHandleName",
            MethodType.methodType(void.class, String.class, String.class, String.class));
    private static final MethodHandle STATIC_SETTER_FIELD_WRAP_HOOK = resolveStaticSetterWrapHook(
            "onBeforeStaticSetterMethodHandle",
            MethodType.methodType(void.class, Field.class));

    private static MethodHandle resolveStaticSetterWrapHook(String name, MethodType type) {
        try {
            return MethodHandles.lookup().findStatic(RewindStaticUndoLog.class, name, type);
        } catch (Throwable t) {
            return null;
        }
    }

    public static void onBeforeStaticSetterMethodHandle(Class<?> refc, String fieldName) {
        onBeforeStaticSetterMethodHandle(refc, fieldName, null);
    }

    public static void onBeforeStaticSetterMethodHandle(Class<?> refc, String fieldName, String descriptor) {
        if (!ACTIVE || refc == null || fieldName == null) {
            return;
        }
        Field declared = RewindScheduler.findDeclaringField(refc, fieldName, descriptor);
        Class<?> ownerCls = declared != null ? declared.getDeclaringClass() : refc;
        String ownerInternal = ownerCls.getName().replace('.', '/');
        if (RewindVarHandles.isStaticUndoSkippedOwner(ownerInternal)) {
            return;
        }
        RewindHooks.onLookupFindSetter(ownerCls, fieldName);
        requireRetire("methodhandle_static_setter:" + ownerInternal + "." + fieldName);
    }

    public static void onBeforeStaticSetterMethodHandleName(
            String ownerInternalName, String fieldName, String descriptor) {
        if (!ACTIVE || ownerInternalName == null || fieldName == null) {
            return;
        }
        String normOwner = normalizeOwner(ownerInternalName);
        Class<?> refc = loadClassWithoutInit(normOwner);
        if (refc != null) {
            onBeforeStaticSetterMethodHandle(refc, fieldName, descriptor);
            return;
        }
        if (RewindVarHandles.isStaticUndoSkippedOwner(normOwner)) {
            return;
        }
        RewindHooks.invalidateField(normOwner, fieldName);
        requireRetire("methodhandle_static_setter:" + normOwner + "." + fieldName);
    }

    public static MethodHandle onLdcStaticSetterMethodHandle(
            MethodHandle mh, Class<?> refc, String fieldName, String descriptor) {
        onBeforeStaticSetterMethodHandle(refc, fieldName, descriptor);
        if (mh == null || refc == null || fieldName == null || STATIC_SETTER_WRAP_HOOK == null) {
            return mh;
        }
        Field declared = RewindScheduler.findDeclaringField(refc, fieldName, descriptor);
        Class<?> ownerCls = declared != null ? declared.getDeclaringClass() : refc;
        String ownerInternal = ownerCls.getName().replace('.', '/');
        if (RewindVarHandles.isStaticUndoSkippedOwner(ownerInternal)) {
            return mh;
        }
        try {
            MethodHandle pre = MethodHandles.insertArguments(
                    STATIC_SETTER_WRAP_HOOK, 0, refc, fieldName, descriptor);
            return RewindHooks.registerWrappedMethodHandle(MethodHandles.foldArguments(mh, pre), mh);
        } catch (Throwable ignored) {
            return mh;
        }
    }

    public static MethodHandle onLdcStaticSetterMethodHandleName(
            MethodHandle mh, String ownerInternalName, String fieldName, String descriptor) {
        onBeforeStaticSetterMethodHandleName(ownerInternalName, fieldName, descriptor);
        if (mh == null || ownerInternalName == null || fieldName == null || STATIC_SETTER_NAME_WRAP_HOOK == null) {
            return mh;
        }
        String normOwner = normalizeOwner(ownerInternalName);
        if (RewindVarHandles.isStaticUndoSkippedOwner(normOwner)) {
            return mh;
        }
        try {
            MethodHandle pre = MethodHandles.insertArguments(
                    STATIC_SETTER_NAME_WRAP_HOOK, 0, normOwner, fieldName, descriptor);
            return RewindHooks.registerWrappedMethodHandle(MethodHandles.foldArguments(mh, pre), mh);
        } catch (Throwable ignored) {
            return mh;
        }
    }

    public static void onBeforeStaticSetterMethodHandle(Field field) {
        if (!ACTIVE || field == null || !Modifier.isStatic(field.getModifiers())) {
            return;
        }
        Class<?> declaring = field.getDeclaringClass();
        if (declaring == null) {
            return;
        }
        String ownerInternal = declaring.getName().replace('.', '/');
        if (RewindVarHandles.isStaticUndoSkippedOwner(ownerInternal)) {
            return;
        }
        RewindHooks.onLookupFindSetter(declaring, field.getName());
        requireRetire("methodhandle_unreflect_static_setter:" + ownerInternal + "." + field.getName());
    }

    public static MethodHandle onUnreflectStaticSetterMethodHandle(MethodHandle mh, Field field) {
        onBeforeStaticSetterMethodHandle(field);
        if (mh == null || field == null || !Modifier.isStatic(field.getModifiers())
                || STATIC_SETTER_FIELD_WRAP_HOOK == null) {
            return mh;
        }
        Class<?> declaring = field.getDeclaringClass();
        if (declaring == null) {
            return mh;
        }
        String ownerInternal = declaring.getName().replace('.', '/');
        if (RewindVarHandles.isStaticUndoSkippedOwner(ownerInternal)) {
            return mh;
        }
        try {
            MethodHandle pre = MethodHandles.insertArguments(STATIC_SETTER_FIELD_WRAP_HOOK, 0, field);
            return RewindHooks.registerWrappedMethodHandle(MethodHandles.foldArguments(mh, pre), mh);
        } catch (Throwable ignored) {
            return mh;
        }
    }

    public static void onBeforeReflectivePutStatic(Field field) {
        if (onBeforeReflectivePutStaticOrDefer(field)) {
            requireRetireForReflectiveField(field);
        }
    }

    /**
     * Prepares static-undo bookkeeping before a reflective {@code Field.set*} write without
     * forcing {@code <clinit>} before the caller-sensitive access check runs.
     *
     * @return {@code true} if the declaring class is not yet known to be initialized and
     * accessibility could not be safely established without changing {@code IllegalAccessException}
     * semantics (in which case the caller should retire the loader if the write succeeds).
     */
    public static boolean onBeforeReflectivePutStaticOrDefer(Field field) {
        if (!ACTIVE || field == null || !Modifier.isStatic(field.getModifiers())) {
            return false;
        }
        Class<?> declaring = field.getDeclaringClass();
        if (declaring == null) {
            return false;
        }
        String ownerInternal = declaring.getName().replace('.', '/');
        if (RewindVarHandles.isStaticUndoSkippedOwner(ownerInternal)) {
            return false;
        }
        if (isSameClinitTarget(currentActiveClinitToken(), declaring)) {
            return false;
        }
        if (!isClassKnownInitialized(declaring) && !isSafelyAccessibleWithoutCallerCheck(field, declaring)) {
            return true;
        }
        String fieldName = field.getName();
        String descriptor = RewindVarHandles.fieldDescriptor(field.getType());
        int access = field.getModifiers() | (field.isSynthetic() ? ACCESS_SYNTHETIC : 0);
        int slotId = registerStaticField(ownerInternal, fieldName, descriptor, access, declaring.isEnum());
        onBeforePutStatic(declaring, slotId);
        return false;
    }

    public static void requireRetireForReflectiveField(Field field) {
        if (!ACTIVE || field == null || !Modifier.isStatic(field.getModifiers())) {
            return;
        }
        Class<?> declaring = field.getDeclaringClass();
        if (declaring == null) {
            return;
        }
        String ownerInternal = declaring.getName().replace('.', '/');
        if (RewindVarHandles.isStaticUndoSkippedOwner(ownerInternal)) {
            return;
        }
        requireRetire("reflective_putstatic_uninitialized:" + ownerInternal + "." + field.getName());
    }

    private static boolean isClassKnownInitialized(Class<?> cls) {
        synchronized (LOG_LOCK) {
            return INITIALIZED_CLASSES.containsKey(cls);
        }
    }

    private static boolean isSafelyAccessibleWithoutCallerCheck(Field field, Class<?> declaring) {
        if (Modifier.isFinal(field.getModifiers())) {
            return false;
        }
        if (field.isAccessible()) {
            return true;
        }
        if (!Modifier.isPublic(field.getModifiers())) {
            return false;
        }
        for (Class<?> enc = declaring; enc != null; enc = enc.getDeclaringClass()) {
            if (!Modifier.isPublic(enc.getModifiers())) {
                return false;
            }
        }
        return RewindJava9Support.isPackageUnconditionallyExported(declaring);
    }

    public static void onBeforePutStatic(Class<?> ownerClass, int slotId) {
        if (!ACTIVE || slotId < 0) {
            return;
        }
        SlotEntry[] arr = slots;
        if (slotId >= arr.length) {
            return;
        }
        SlotEntry entry = arr[slotId];
        if (entry == null) {
            return;
        }
        Class<?> declaringClass = null;
        Field resolvedField = null;
        boolean resolutionFailed = false;
        String failureReason = null;
        if (ownerClass != null && entry.cachedSymbolicClass == ownerClass) {
            declaringClass = entry.cachedOwnerClass;
            resolvedField = entry.cachedField;
        }
        if (declaringClass == null || resolvedField == null) {
            Class<?> symbolicClass = ownerClass != null ? ownerClass : loadClassWithoutInit(entry.ownerInternalName);
            if (symbolicClass != null) {
                String[] failureOut = new String[1];
                Field found = findStaticFieldInHierarchy(symbolicClass, entry.fieldName, entry.descriptor, failureOut);
                if (found != null) {
                    declaringClass = found.getDeclaringClass();
                    if (trySetAccessible(found, entry, failureOut)) {
                        resolvedField = found;
                    } else {
                        resolutionFailed = true;
                        failureReason = failureOut[0];
                    }
                } else {
                    resolutionFailed = true;
                    failureReason = failureOut[0] != null
                            ? failureOut[0]
                            : ("static_undo_unresolved:" + entry.ownerInternalName + "."
                                    + entry.fieldName + ":" + entry.descriptor);
                }
            } else {
                resolutionFailed = true;
                failureReason = "static_undo_class_unresolved:" + entry.ownerInternalName;
            }
        }
        if (resolutionFailed && failureReason != null) {
            requireRetire(failureReason);
        }
        Class<?> targetClass = declaringClass != null ? declaringClass : ownerClass;
        Object activeClinit = currentActiveClinitToken();
        if (isSameClinitTarget(activeClinit, targetClass)) {
            return;
        }
        if (declaringClass != null && resolvedField != null && entry.cachedOwnerClass != declaringClass) {
            ensureOwnerClassInitialized(declaringClass);
        }
        if (activeClinit != null && targetClass != null && !isSameClinitTarget(activeClinit, targetClass)) {
            requireRetire("clinit_foreign_write:" + activeClinitDisplayName(activeClinit) + "->"
                    + targetClass.getName() + "." + entry.fieldName);
        }
        int ep = currentEpoch;
        if (declaringClass != null && entry.recordedEpoch == ep && entry.recordedOwnerClass == declaringClass) {
            return;
        }
        if (resolutionFailed) {
            synchronized (LOG_LOCK) {
                if (ACTIVE) {
                    failEpochLocked(failureReason != null
                            ? failureReason
                            : (entry.ownerInternalName + "." + entry.fieldName + " could not be resolved"));
                }
            }
            return;
        }
        recordFirstWriteLocked(entry, ownerClass, declaringClass, resolvedField, ep);
    }

    private static void ensureOwnerClassInitialized(Class<?> ownerClass) {
        try {
            Class.forName(ownerClass.getName(), true, ownerClass.getClassLoader());
            synchronized (LOG_LOCK) {
                INITIALIZED_CLASSES.put(ownerClass, Boolean.TRUE);
            }
        } catch (ExceptionInInitializerError err) {
            requireRetire("clinit_failed:" + ownerClass.getName());
            throw err;
        } catch (ClassNotFoundException | LinkageError ignored) {
        }
    }

    private static void recordFirstWriteLocked(
            SlotEntry entry,
            Class<?> symbolicOwnerClass,
            Class<?> declaringClass,
            Field resolvedField,
            int ep) {
        synchronized (LOG_LOCK) {
            if (!ACTIVE || (declaringClass != null
                    && entry.recordedEpoch == ep && entry.recordedOwnerClass == declaringClass)) {
                return;
            }
            try {
                Field f = entry.cachedField;
                Class<?> actualOwner = declaringClass;
                // WARM-08: never reuse a Field resolved against another class (e.g. the same name defined by a
                // retired loader). With no owner class (pre-1.5 class files) resolve afresh via the TCCL.
                if (f == null || symbolicOwnerClass == null || actualOwner == null
                        || entry.cachedOwnerClass != actualOwner) {
                    f = resolvedField != null ? resolvedField : resolveField(symbolicOwnerClass, entry);
                    if (f == null) {
                        failEpochLocked(entry.ownerInternalName + "." + entry.fieldName + " could not be resolved");
                        return;
                    }
                    actualOwner = f.getDeclaringClass();
                    entry.cachedField = f;
                    entry.cachedOwnerClass = actualOwner;
                    entry.cachedSymbolicClass = symbolicOwnerClass;
                }
                if (Modifier.isFinal(f.getModifiers())) {
                    failEpochLocked(entry.ownerInternalName + "." + entry.fieldName + " is final");
                    return;
                }
                UndoRecord rec = new UndoRecord(entry, f);
                switch (rec.kind) {
                    case 'Z':
                        rec.origZ = f.getBoolean(null);
                        break;
                    case 'B':
                        rec.origB = f.getByte(null);
                        break;
                    case 'C':
                        rec.origC = f.getChar(null);
                        break;
                    case 'S':
                        rec.origS = f.getShort(null);
                        break;
                    case 'I':
                        rec.origI = f.getInt(null);
                        break;
                    case 'J':
                        rec.origJ = f.getLong(null);
                        break;
                    case 'F':
                        rec.origF = f.getFloat(null);
                        break;
                    case 'D':
                        rec.origD = f.getDouble(null);
                        break;
                    default:
                        rec.origL = f.get(null);
                        break;
                }
                entry.recordedEpoch = ep;
                entry.recordedOwnerClass = actualOwner;
                INITIALIZED_CLASSES.put(actualOwner, Boolean.TRUE);
                if (dirtyCount >= dirtySlots.length) {
                    dirtySlots = Arrays.copyOf(dirtySlots, dirtySlots.length * 2);
                }
                dirtySlots[dirtyCount++] = rec;
            } catch (ExceptionInInitializerError err) {
                Class<?> errOwner = declaringClass != null ? declaringClass : symbolicOwnerClass;
                if (errOwner != null) {
                    requireRetire("clinit_failed:" + errOwner.getName());
                }
                failEpochLocked(entry.ownerInternalName + "." + entry.fieldName + " could not be recorded: " + err);
                throw err;
            } catch (Throwable t) {
                failEpochLocked(entry.ownerInternalName + "." + entry.fieldName + " could not be recorded: " + t);
            }
        }
    }

    private static void failEpochLocked(String reason) {
        epochRollbackFailed = true;
        if (epochFailureReason == null) {
            epochFailureReason = reason;
        }
    }

    private static Field resolveField(Class<?> ownerClass, SlotEntry entry) {
        Class<?> cls = ownerClass;
        if (cls == null && entry.ownerInternalName != null && !entry.ownerInternalName.isEmpty()) {
            cls = loadClassWithoutInit(entry.ownerInternalName);
            if (cls == null) {
                return null;
            }
        }
        String[] failureOut = new String[1];
        Field found = findStaticFieldInHierarchy(cls, entry.fieldName, entry.descriptor, failureOut);
        if (found != null) {
            if (!trySetAccessible(found, entry, failureOut)) {
                if (failureOut[0] != null) {
                    requireRetire(failureOut[0]);
                }
                return null;
            }
        } else if (failureOut[0] != null) {
            requireRetire(failureOut[0]);
        }
        return found;
    }

    private static boolean trySetAccessible(Field f, SlotEntry entry, String[] failureOut) {
        try {
            f.setAccessible(true);
            return true;
        } catch (ExceptionInInitializerError err) {
            throw err;
        } catch (LinkageError | RuntimeException err) {
            if (failureOut != null && failureOut.length > 0 && failureOut[0] == null) {
                failureOut[0] = "static_undo_inaccessible:" + entry.ownerInternalName + "."
                        + entry.fieldName + ":" + err;
            }
            return false;
        }
    }

    private static Field findStaticFieldInHierarchy(
            Class<?> cls, String fieldName, String descriptor, String[] failureOut) {
        if (cls == null || fieldName == null || descriptor == null || descriptor.isEmpty()) {
            return null;
        }
        boolean[] instanceShadowedOut = new boolean[1];
        return findStaticFieldInHierarchy(
                cls, fieldName, descriptor, new HashSet<Class<?>>(), failureOut, instanceShadowedOut);
    }

    private static Field findStaticFieldInHierarchy(
            Class<?> cls,
            String fieldName,
            String descriptor,
            Set<Class<?>> visited,
            String[] failureOut,
            boolean[] instanceShadowedOut) {
        Class<?> cur = cls;
        while (cur != null && visited.add(cur)) {
            Field exact = findDeclaredFieldWithDescriptor(cur, fieldName, descriptor, failureOut);
            if (failureOut != null && failureOut[0] != null) {
                return null;
            }
            if (exact != null) {
                if (Modifier.isStatic(exact.getModifiers())) {
                    return exact;
                }
                instanceShadowedOut[0] = true;
                return null;
            }
            Class<?>[] ifaces;
            try {
                ifaces = cur.getInterfaces();
            } catch (ExceptionInInitializerError err) {
                throw err;
            } catch (LinkageError | RuntimeException err) {
                if (failureOut != null && failureOut.length > 0 && failureOut[0] == null) {
                    failureOut[0] = "static_undo_reflection_error:" + cur.getName() + "." + fieldName + ":" + err;
                }
                return null;
            }
            for (Class<?> iface : ifaces) {
                Field f = findStaticFieldInHierarchy(
                        iface, fieldName, descriptor, visited, failureOut, instanceShadowedOut);
                if ((failureOut != null && failureOut[0] != null) || instanceShadowedOut[0]) {
                    return null;
                }
                if (f != null) {
                    return f;
                }
            }
            try {
                cur = cur.getSuperclass();
            } catch (ExceptionInInitializerError err) {
                throw err;
            } catch (LinkageError | RuntimeException err) {
                if (failureOut != null && failureOut.length > 0 && failureOut[0] == null) {
                    failureOut[0] = "static_undo_reflection_error:" + cur.getName() + "." + fieldName + ":" + err;
                }
                return null;
            }
        }
        return null;
    }

    private static Field findDeclaredFieldWithDescriptor(
            Class<?> cur, String fieldName, String descriptor, String[] failureOut) {
        try {
            Field f = cur.getDeclaredField(fieldName);
            if (fieldMatchesDescriptor(f, descriptor)) {
                return f;
            }
            // JVMS allows a class to declare multiple fields with the same name and distinct descriptors.
            for (Field candidate : cur.getDeclaredFields()) {
                if (fieldName.equals(candidate.getName()) && fieldMatchesDescriptor(candidate, descriptor)) {
                    return candidate;
                }
            }
            return null;
        } catch (NoSuchFieldException ignored) {
            return null;
        } catch (ExceptionInInitializerError err) {
            throw err;
        } catch (LinkageError | RuntimeException err) {
            if (failureOut != null && failureOut.length > 0 && failureOut[0] == null) {
                failureOut[0] = "static_undo_reflection_error:" + cur.getName() + "." + fieldName + ":" + err;
            }
            return null;
        }
    }

    private static boolean fieldMatchesDescriptor(Field f, String descriptor) {
        if (f == null || descriptor == null || descriptor.isEmpty()) {
            return false;
        }
        Class<?> type = f.getType();
        if (type == null) {
            return false;
        }
        if (type.isPrimitive()) {
            if (descriptor.length() != 1) {
                return false;
            }
            char c = descriptor.charAt(0);
            if (type == int.class) return c == 'I';
            if (type == boolean.class) return c == 'Z';
            if (type == long.class) return c == 'J';
            if (type == double.class) return c == 'D';
            if (type == float.class) return c == 'F';
            if (type == byte.class) return c == 'B';
            if (type == char.class) return c == 'C';
            if (type == short.class) return c == 'S';
            return false;
        }
        if (type.isArray()) {
            return descriptor.charAt(0) == '[' && descriptor.equals(type.getName().replace('.', '/'));
        }
        return descriptor.equals("L" + type.getName().replace('.', '/') + ";");
    }

    public static void markUnsafeClass(String ownerInternalName) {
        String owner = ownerInternalName != null ? normalizeOwner(ownerInternalName) : "";
        markUnsafe(owner, (owner.isEmpty() ? "<unknown class>" : owner.replace('/', '.'))
                + " is marked unsafe for static undo");
    }

    private static void markUnsafe(String owner, String reason) {
        if (owner != null && !owner.isEmpty()) {
            UNSAFE_CLASSES.add(owner);
        }
        synchronized (LOG_LOCK) {
            if (unsafeReason == null) {
                unsafeReason = reason;
            }
            hasUnsafeClassFlag = true;
        }
    }

    public static boolean hasUnsafeClass() {
        return hasUnsafeClassFlag;
    }

    /**
     * Requests that the loader used by the current (or next) epoch is not reused: the next
     * {@link #rollbackEpoch()} returns {@code false}. One-shot, unlike the unsafe-class flag. For callers that know
     * the loader is stale for reasons this log cannot see (for example a changed transformation configuration).
     */
    public static void requireRetire(String reason) {
        synchronized (LOG_LOCK) {
            String normalized = reason != null && !reason.isEmpty() ? reason : "retire requested";
            if (pendingRetireReason == null
                    || (normalized.startsWith("clinit_failed:")
                    && !pendingRetireReason.startsWith("clinit_failed:"))) {
                pendingRetireReason = normalized;
            }
        }
    }

    public static void beginEpoch() {
        synchronized (LOG_LOCK) {
            int next = currentEpoch + 1;
            if (next <= 0) {
                next = 1;
                SlotEntry[] arr = slots;
                int count = slotCount;
                for (int i = 0; i < count; i++) {
                    SlotEntry entry = arr[i];
                    if (entry != null) {
                        entry.recordedEpoch = -1;
                        entry.recordedOwnerClass = null;
                    }
                }
            }
            currentEpoch = next;
            for (int i = 0; i < dirtyCount; i++) {
                UndoRecord rec = dirtySlots[i];
                if (rec != null) {
                    rec.slot.recordedOwnerClass = null;
                }
                dirtySlots[i] = null;
            }
            dirtyCount = 0;
            epochRollbackFailed = false;
            epochFailureReason = null;
            lastRollbackClean = true;
            ACTIVE = true;
        }
    }

    /**
     * Restores every recorded static and reports whether the loader may be reused for the next run. Returns
     * {@code false} when a write could not be undone, when any registered static may hold mutable state
     * (sticky), or when {@link #requireRetire(String)} was called; the caller must then retire the loader.
     */
    public static boolean rollbackEpoch() {
        synchronized (LOG_LOCK) {
            ACTIVE = false;
            long startNs = System.nanoTime();
            boolean clean = !epochRollbackFailed;
            // Newest first: two slots may alias one Field (Sub#x resolving to Base.x), and the oldest record
            // holds the true pre-epoch value, so it must be written last.
            for (int i = dirtyCount - 1; i >= 0; i--) {
                UndoRecord rec = dirtySlots[i];
                dirtySlots[i] = null;
                if (rec == null) {
                    continue;
                }
                try {
                    Field f = rec.field;
                    switch (rec.kind) {
                        case 'Z':
                            f.setBoolean(null, rec.origZ);
                            break;
                        case 'B':
                            f.setByte(null, rec.origB);
                            break;
                        case 'C':
                            f.setChar(null, rec.origC);
                            break;
                        case 'S':
                            f.setShort(null, rec.origS);
                            break;
                        case 'I':
                            f.setInt(null, rec.origI);
                            break;
                        case 'J':
                            f.setLong(null, rec.origJ);
                            break;
                        case 'F':
                            f.setFloat(null, rec.origF);
                            break;
                        case 'D':
                            f.setDouble(null, rec.origD);
                            break;
                        default:
                            f.set(null, rec.origL);
                            break;
                    }
                } catch (Throwable t) {
                    clean = false;
                    if (epochFailureReason == null) {
                        epochFailureReason = rec.slot.ownerInternalName + "." + rec.slot.fieldName
                                + " could not be restored: " + t;
                    }
                } finally {
                    rec.origL = null;
                    rec.slot.recordedOwnerClass = null;
                }
            }
            dirtyCount = 0;
            lastRollbackNanos = System.nanoTime() - startNs;
            lastRollbackClean = clean;
            String reason = null;
            if (pendingRetireReason != null) {
                reason = pendingRetireReason;
            } else if (hasUnsafeClassFlag) {
                reason = unsafeReason != null ? unsafeReason : "a class is marked unsafe for static undo";
            } else if (!clean) {
                reason = epochFailureReason != null ? epochFailureReason : "static rollback was incomplete";
            }
            pendingRetireReason = null;
            if (reason == null) {
                return true;
            }
            retireGenerationLocked(reason);
            return false;
        }
    }

    /**
     * Clears cached reflective {@link Field} and {@link Class} references across all static-undo slots
     * (and initialization state) while preserving numeric slot IDs so a retired/discarded loader is never pinned.
     */
    public static void clearReflectiveCache() {
        synchronized (LOG_LOCK) {
            clearReflectiveCacheLocked();
        }
    }

    private static void clearReflectiveCacheLocked() {
        SlotEntry[] arr = slots;
        int count = slotCount;
        for (int i = 0; i < count; i++) {
            SlotEntry entry = arr[i];
            if (entry != null) {
                entry.cachedSymbolicClass = null;
                entry.cachedField = null;
                entry.cachedOwnerClass = null;
                entry.recordedOwnerClass = null;
            }
        }
        INITIALIZED_CLASSES.clear();
    }

    /** The caller retires the loader: drop every cached reflective handle so the slot table does not pin it. */
    private static void retireGenerationLocked(String reason) {
        retireReason = reason;
        retiredGenerations++;
        clearReflectiveCacheLocked();
        if (!retireNoticePrinted) {
            retireNoticePrinted = true;
            try {
                // Straight to fd 2: the warm runner redirects System.err to a sink while a run is active.
                PrintStream err = new PrintStream(new FileOutputStream(FileDescriptor.err), true);
                err.println("[rewind] static undo log: shared loader retired: " + reason);
            } catch (Throwable ignored) {
            }
        }
    }

    /** Reason the most recent generation was retired, or {@code null} if no rollback has refused reuse. */
    public static String getRetireReason() {
        return retireReason;
    }

    /** Number of rollbacks that refused reuse (each one retires a loader generation in the runner). */
    public static int getRetiredGenerations() {
        return retiredGenerations;
    }

    static Class<?> cachedOwnerClassForTest(int slotId) {
        SlotEntry[] arr = slots;
        SlotEntry entry = slotId >= 0 && slotId < arr.length ? arr[slotId] : null;
        return entry != null ? entry.cachedOwnerClass : null;
    }

    public static int getDirtyCount() {
        synchronized (LOG_LOCK) {
            return dirtyCount;
        }
    }

    public static long getLastRollbackNanos() {
        return lastRollbackNanos;
    }

    public static boolean isLastRollbackClean() {
        return lastRollbackClean;
    }

    public static int getCurrentEpoch() {
        return currentEpoch;
    }

    public static void resetForTest() {
        synchronized (LOG_LOCK) {
            ACTIVE = false;
            currentEpoch = 0;
            slotCount = 0;
            dirtyCount = 0;
            epochRollbackFailed = false;
            epochFailureReason = null;
            lastRollbackClean = true;
            lastRollbackNanos = 0L;
            hasUnsafeClassFlag = false;
            unsafeReason = null;
            pendingRetireReason = null;
            retireReason = null;
            retiredGenerations = 0;
            slots = new SlotEntry[256];
            dirtySlots = new UndoRecord[128];
            SLOT_BY_KEY.clear();
            UNSAFE_CLASSES.clear();
            INITIALIZED_CLASSES.clear();
            ACTIVE_CLINITS.remove();
        }
    }
}
