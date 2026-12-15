package dev.rewind.rt;

import java.lang.invoke.MethodHandle;
import java.lang.invoke.MethodHandles;
import java.lang.invoke.MethodType;
import java.lang.invoke.VarHandle;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;

/**
 * Java 9+ VarHandle helpers of {@link RewindVarHandles}. Every access goes through
 * {@code toMethodHandle(mode).invokeWithArguments}, so no call-site type is guessed (A1:BC-06) and an exact handle
 * is never invoked with a type it rejects.
 */
final class RewindVarHandleSupport {

    /** {@code VarHandle.hasInvokeExactBehavior()} (JDK 16+), or null. */
    private static final Method HAS_INVOKE_EXACT_BEHAVIOR = resolveHasInvokeExactBehavior();
    private static final MethodHandle FOLD_TO_METHOD_HANDLE = resolveSelfStatic(
            "foldToMethodHandle",
            MethodType.methodType(MethodHandle.class, MethodHandle.class, VarHandle.class, VarHandle.AccessMode.class));
    private static final MethodHandle FOLD_DERIVED_VH = resolveSelfStatic(
            "foldDerivedVarHandle",
            MethodType.methodType(VarHandle.class, VarHandle.class, VarHandle.class));
    private static final MethodHandle FILTER_ARRAY_ELEMENT_VH = resolveSelfStatic(
            "filterArrayElementVarHandle",
            MethodType.methodType(VarHandle.class, VarHandle.class));
    private static final MethodHandle FOLD_BYTE_ARRAY_VIEW_VH = resolveSelfStatic(
            "foldByteArrayViewVarHandle",
            MethodType.methodType(VarHandle.class, VarHandle.class, Class.class, ByteOrder.class));
    private static final MethodHandle FOLD_BYTE_BUFFER_VIEW_VH = resolveSelfStatic(
            "foldByteBufferViewVarHandle",
            MethodType.methodType(VarHandle.class, VarHandle.class, Class.class, ByteOrder.class));
    private static final MethodHandle FOLD_FIND_FIELD_VH = resolveSelfStatic(
            "foldFindFieldVarHandle",
            MethodType.methodType(VarHandle.class, VarHandle.class, MethodHandles.Lookup.class,
                    Class.class, String.class, Class.class, boolean.class));
    private static final MethodHandle FILTER_UNREFLECT_FIELD_PRE = resolveSelfStatic(
            "filterUnreflectFieldPre",
            MethodType.methodType(Field.class, Field.class));
    private static final MethodHandle FOLD_UNREFLECT_VH = resolveSelfStatic(
            "foldUnreflectVarHandle",
            MethodType.methodType(VarHandle.class, VarHandle.class, MethodHandles.Lookup.class, Field.class));
    private static final MethodHandle FOLD_VARHANDLE_INVOKER = resolveSelfStatic(
            "foldVarHandleInvoker",
            MethodType.methodType(MethodHandle.class, MethodHandle.class, VarHandle.AccessMode.class,
                    MethodType.class, boolean.class));
    private static final MethodHandle FOLD_CB_FIELD_VH = resolveSelfStatic(
            "foldConstantBootstrapFieldVarHandle",
            MethodType.methodType(VarHandle.class, VarHandle.class, MethodHandles.Lookup.class,
                    String.class, Class.class, Class.class, Class.class, boolean.class));

    private RewindVarHandleSupport() {
    }

    private static Method resolveHasInvokeExactBehavior() {
        try {
            return VarHandle.class.getMethod("hasInvokeExactBehavior");
        } catch (Throwable t) {
            return null;
        }
    }

    private static MethodHandle resolveSelfStatic(String name, MethodType type) {
        try {
            return MethodHandles.lookup().findStatic(RewindVarHandleSupport.class, name, type);
        } catch (Throwable t) {
            return null;
        }
    }

    @SuppressWarnings("unused")
    private static MethodHandle foldToMethodHandle(
            MethodHandle mh, VarHandle vh, VarHandle.AccessMode mode) {
        RewindVarHandles.onToMethodHandle(vh, mode);
        return RewindJava9Hooks.wrapToMethodHandle(mh, vh, mode);
    }

    @SuppressWarnings("unused")
    private static VarHandle foldDerivedVarHandle(VarHandle derived, VarHandle source) {
        RewindVarHandles.registerDerivedHandle(source, derived);
        return derived;
    }

    @SuppressWarnings("unused")
    private static VarHandle filterArrayElementVarHandle(VarHandle vh) {
        RewindVarHandles.registerArrayElementHandle(vh);
        return vh;
    }

    @SuppressWarnings("unused")
    private static VarHandle foldByteArrayViewVarHandle(
            VarHandle vh, Class<?> viewArrayClass, ByteOrder byteOrder) {
        RewindVarHandles.registerByteArrayViewHandle(vh, viewArrayClass, byteOrder);
        return vh;
    }

    @SuppressWarnings("unused")
    private static VarHandle foldByteBufferViewVarHandle(
            VarHandle vh, Class<?> viewArrayClass, ByteOrder byteOrder) {
        RewindVarHandles.registerByteBufferViewHandle(vh, viewArrayClass, byteOrder);
        return vh;
    }

    @SuppressWarnings("unused")
    private static VarHandle foldFindFieldVarHandle(
            VarHandle vh, MethodHandles.Lookup ignored, Class<?> recv, String name, Class<?> type, boolean isStatic) {
        RewindVarHandles.registerFieldHandle(vh, recv, name, type, isStatic);
        return vh;
    }

    @SuppressWarnings("unused")
    private static Field filterUnreflectFieldPre(Field f) {
        RewindHooks.onFieldSetAccessible(f, true);
        return f;
    }

    @SuppressWarnings("unused")
    private static VarHandle foldUnreflectVarHandle(
            VarHandle vh, MethodHandles.Lookup ignored, Field f) {
        RewindVarHandles.registerReflectedFieldHandle(vh, f);
        return vh;
    }

    @SuppressWarnings("unused")
    private static MethodHandle foldVarHandleInvoker(
            MethodHandle mh, VarHandle.AccessMode mode, MethodType type, boolean exact) {
        return RewindJava9Hooks.wrapVarHandleInvokerHandle(mh, mode, type, exact);
    }

    @SuppressWarnings("unused")
    private static VarHandle foldConstantBootstrapFieldVarHandle(
            VarHandle vh, MethodHandles.Lookup ignored, String name, Class<?> vhType,
            Class<?> decl, Class<?> fieldType, boolean isStatic) {
        RewindVarHandles.registerFieldHandle(vh, decl, name, fieldType, isStatic);
        return vh;
    }

    /** Plain read of the handle's variable at {@code coords}, or {@link RewindScheduler#UNKNOWN_OLD_VALUE}. */
    static Object readPlain(Object vh, Object[] coords) {
        if (!(vh instanceof VarHandle)) {
            return RewindScheduler.UNKNOWN_OLD_VALUE;
        }
        VarHandle h = (VarHandle) vh;
        try {
            if (!h.isAccessModeSupported(VarHandle.AccessMode.GET)
                    || h.coordinateTypes().size() != coords.length) {
                return RewindScheduler.UNKNOWN_OLD_VALUE;
            }
            return h.toMethodHandle(VarHandle.AccessMode.GET).invokeWithArguments(coords);
        } catch (Throwable t) {
            return RewindScheduler.UNKNOWN_OLD_VALUE;
        }
    }

    /** Number of coordinates of the VarHandle, or -1 if unknown / unavailable. */
    static int coordinateCount(Object vh) {
        if (!(vh instanceof VarHandle)) {
            return -1;
        }
        try {
            return ((VarHandle) vh).coordinateTypes().size();
        } catch (Throwable t) {
            return -1;
        }
    }

    /** Variable type of the VarHandle, or null if unknown / unavailable. */
    static Class<?> varType(Object vh) {
        if (!(vh instanceof VarHandle)) {
            return null;
        }
        try {
            return ((VarHandle) vh).varType();
        } catch (Throwable t) {
            return null;
        }
    }

    /** Whether coordinate 0 of the VarHandle is a primitive type. */
    static boolean isFirstCoordinatePrimitive(Object vh) {
        if (!(vh instanceof VarHandle)) {
            return false;
        }
        try {
            List<Class<?>> coords = ((VarHandle) vh).coordinateTypes();
            return !coords.isEmpty() && coords.get(0).isPrimitive();
        } catch (Throwable t) {
            return false;
        }
    }

    /** Whether {@code accessMode} is a mutating {@code VarHandle.AccessMode} (anything other than plain/volatile/acquire/opaque GET). */
    static boolean isMutatingAccessMode(Object accessMode) {
        if (!(accessMode instanceof VarHandle.AccessMode)) {
            return false;
        }
        VarHandle.AccessMode mode = (VarHandle.AccessMode) accessMode;
        switch (mode) {
            case GET:
            case GET_VOLATILE:
            case GET_ACQUIRE:
            case GET_OPAQUE:
                return false;
            default:
                return true;
        }
    }

    /** Whether {@code vh} supports {@code accessMode}. */
    static boolean isAccessModeSupported(Object vh, Object accessMode) {
        if (!(vh instanceof VarHandle) || !(accessMode instanceof VarHandle.AccessMode)) {
            return false;
        }
        try {
            return ((VarHandle) vh).isAccessModeSupported((VarHandle.AccessMode) accessMode);
        } catch (Throwable t) {
            return false;
        }
    }

    /** Whether {@code accessMode} and {@code methodType} are compatible with {@code vh} for invoker dispatch. */
    static boolean isInvokerTypeCompatible(Object vh, Object accessMode, Object methodType, boolean exact) {
        if (!(vh instanceof VarHandle) || !(accessMode instanceof VarHandle.AccessMode)) {
            return false;
        }
        VarHandle h = (VarHandle) vh;
        VarHandle.AccessMode mode = (VarHandle.AccessMode) accessMode;
        try {
            if (!h.isAccessModeSupported(mode)) {
                return false;
            }
            if (!(methodType instanceof MethodType)) {
                return true;
            }
            MethodType expectedType = (MethodType) methodType;
            MethodType amt = h.accessModeType(mode);
            if (exact || hasInvokeExactBehavior(h)) {
                return amt.equals(expectedType);
            }
            h.toMethodHandle(mode).asType(expectedType);
            return true;
        } catch (Throwable t) {
            return false;
        }
    }

    private static VarHandle.AccessMode accessModeForMethodName(String name) {
        if (name == null) {
            return null;
        }
        try {
            return VarHandle.AccessMode.valueFromMethodName(name);
        } catch (IllegalArgumentException ignored) {
            return null;
        }
    }

    static MethodHandle afterLookupFindVirtual(
            MethodHandles.Lookup lookup, Class<?> refc, String name, MethodType type, MethodHandle mh) {
        MethodHandle wrapped = RewindHooks.wrapCommonLookupFindVirtual(lookup, refc, name, type, mh);
        if (refc == VarHandle.class) {
            return wrapVarHandleMethod(wrapped, name, type, null);
        }
        if (refc == MethodHandles.Lookup.class) {
            return wrapLookupClassVarHandleMethod(wrapped, name, null);
        }
        return wrapped;
    }

    static MethodHandle afterLookupFindStatic(
            MethodHandles.Lookup lookup, Class<?> refc, String name, MethodType type, MethodHandle mh) {
        MethodHandle wrapped = RewindHooks.wrapCommonLookupFindStatic(lookup, refc, name, type, mh);
        if (refc == MethodHandles.class) {
            return wrapMethodHandlesStaticMethod(wrapped, name);
        }
        if (refc != null && "java.lang.invoke.ConstantBootstraps".equals(refc.getName())) {
            return wrapConstantBootstrapsMethod(wrapped, name);
        }
        return wrapped;
    }

    static MethodHandle afterLookupBind(
            MethodHandles.Lookup lookup, Object receiver, String name, MethodType type, MethodHandle mh) {
        MethodHandle wrapped = RewindHooks.wrapCommonLookupBind(lookup, receiver, name, type, mh);
        if (receiver instanceof VarHandle) {
            return wrapVarHandleMethod(wrapped, name, type, (VarHandle) receiver);
        }
        if (receiver instanceof MethodHandles.Lookup) {
            return wrapLookupClassVarHandleMethod(wrapped, name, (MethodHandles.Lookup) receiver);
        }
        return wrapped;
    }

    static MethodHandle afterLookupUnreflect(
            MethodHandles.Lookup lookup, Method method, MethodHandle mh) {
        MethodHandle wrapped = RewindHooks.wrapCommonLookupUnreflect(lookup, method, mh);
        if (method == null || wrapped == null) {
            return wrapped;
        }
        Class<?> decl = method.getDeclaringClass();
        String name = method.getName();
        if (decl == VarHandle.class) {
            MethodType type = method.isVarArgs()
                    ? null
                    : MethodType.methodType(method.getReturnType(), method.getParameterTypes());
            return wrapVarHandleMethod(wrapped, name, type, null);
        }
        if (decl == MethodHandles.class) {
            return wrapMethodHandlesStaticMethod(wrapped, name);
        }
        if (decl == MethodHandles.Lookup.class) {
            return wrapLookupClassVarHandleMethod(wrapped, name, null);
        }
        if ("java.lang.invoke.ConstantBootstraps".equals(decl.getName())) {
            return wrapConstantBootstrapsMethod(wrapped, name);
        }
        return wrapped;
    }

    static Object afterLookupFindVarHandle(
            MethodHandles.Lookup lookup, Class<?> recv, String name, Class<?> type, Object vh) {
        RewindVarHandles.registerFieldHandle(vh, recv, name, type, false);
        return vh;
    }

    static Object afterLookupFindStaticVarHandle(
            MethodHandles.Lookup lookup, Class<?> recv, String name, Class<?> type, Object vh) {
        RewindVarHandles.registerFieldHandle(vh, recv, name, type, true);
        return vh;
    }

    static Object afterLookupUnreflectVarHandle(
            MethodHandles.Lookup lookup, Field field, Object vh) {
        RewindHooks.onFieldSetAccessible(field, true);
        RewindVarHandles.registerReflectedFieldHandle(vh, field);
        return vh;
    }

    static Object afterByteArrayViewVarHandle(
            Class<?> viewArrayClass, ByteOrder byteOrder, Object vh) {
        RewindVarHandles.registerByteArrayViewHandle(vh, viewArrayClass, byteOrder);
        return vh;
    }

    static Object afterByteBufferViewVarHandle(
            Class<?> viewArrayClass, ByteOrder byteOrder, Object vh) {
        RewindVarHandles.registerByteBufferViewHandle(vh, viewArrayClass, byteOrder);
        return vh;
    }

    static Object afterArrayElementVarHandle(Object vh) {
        RewindVarHandles.registerArrayElementHandle(vh);
        return vh;
    }

    static boolean isVarHandleClass(Class<?> cls) {
        return cls != null && VarHandle.class.isAssignableFrom(cls);
    }

    static MethodHandle afterVarHandleToMethodHandle(
            Object vh, Object accessMode, MethodHandle mh) {
        if (!(vh instanceof VarHandle) || !(accessMode instanceof VarHandle.AccessMode) || mh == null) {
            return mh;
        }
        VarHandle varHandle = (VarHandle) vh;
        VarHandle.AccessMode mode = (VarHandle.AccessMode) accessMode;
        RewindVarHandles.onToMethodHandle(varHandle, mode);
        return RewindJava9Hooks.wrapToMethodHandle(mh, varHandle, mode);
    }

    static Object afterVarHandleBehavior(Object source, Object derived) {
        if (source instanceof VarHandle && derived instanceof VarHandle) {
            RewindVarHandles.registerDerivedHandle(source, derived);
        }
        return derived;
    }

    static MethodHandle afterVarHandleInvoker(
            Object accessMode, MethodType type, boolean exact, MethodHandle mh) {
        if (!(accessMode instanceof VarHandle.AccessMode) || type == null || mh == null) {
            return mh;
        }
        return RewindJava9Hooks.wrapVarHandleInvokerHandle(
                mh, (VarHandle.AccessMode) accessMode, type, exact);
    }

    static long byteBufferAlignedOffset(ByteBuffer source, int pos, int unitSize) {
        if (source == null || pos < 0 || unitSize <= 0) {
            return -1L;
        }
        try {
            int mod = source.alignmentOffset(pos, unitSize);
            if (mod < 0) {
                return -1L;
            }
            return mod > 0 ? ((long) pos) + ((long) (unitSize - mod)) : (long) pos;
        } catch (Throwable t) {
            return -1L;
        }
    }

    private static MethodHandle wrapVarHandleMethod(
            MethodHandle mh, String name, MethodType type, VarHandle boundReceiver) {
        if (mh == null || name == null) {
            return mh;
        }
        if ("toMethodHandle".equals(name) && FOLD_TO_METHOD_HANDLE != null) {
            if (boundReceiver == null) {
                return RewindHooks.registerWrappedMethodHandle(
                        MethodHandles.foldArguments(FOLD_TO_METHOD_HANDLE, mh), mh);
            }
            return RewindHooks.registerWrappedMethodHandle(
                    MethodHandles.foldArguments(
                            MethodHandles.insertArguments(FOLD_TO_METHOD_HANDLE, 1, boundReceiver), mh),
                    mh);
        }
        if (("withInvokeExactBehavior".equals(name) || "withInvokeBehavior".equals(name))
                && FOLD_DERIVED_VH != null) {
            if (boundReceiver == null) {
                return RewindHooks.registerWrappedMethodHandle(
                        MethodHandles.foldArguments(FOLD_DERIVED_VH, mh), mh);
            }
            return RewindHooks.registerWrappedMethodHandle(
                    MethodHandles.filterReturnValue(
                            mh, MethodHandles.insertArguments(FOLD_DERIVED_VH, 1, boundReceiver)),
                    mh);
        }
        VarHandle.AccessMode mode = accessModeForMethodName(name);
        if (mode != null) {
            if (boundReceiver == null) {
                return RewindJava9Hooks.wrapVarHandleInvokerHandle(mh, mode, type, false);
            }
            return RewindJava9Hooks.wrapBoundVarHandleMethod(mh, boundReceiver, mode, type);
        }
        return mh;
    }

    private static MethodHandle wrapLookupClassVarHandleMethod(
            MethodHandle mh, String name, MethodHandles.Lookup boundLookup) {
        if (mh == null || name == null) {
            return mh;
        }
        if (("findVarHandle".equals(name) || "findStaticVarHandle".equals(name))
                && FOLD_FIND_FIELD_VH != null) {
            boolean isStatic = "findStaticVarHandle".equals(name);
            if (boundLookup == null && mh.type().parameterCount() == 4) {
                MethodHandle post = MethodHandles.insertArguments(FOLD_FIND_FIELD_VH, 5, Boolean.valueOf(isStatic));
                return RewindHooks.registerWrappedMethodHandle(MethodHandles.foldArguments(post, mh), mh);
            }
            if (boundLookup != null && mh.type().parameterCount() == 3) {
                MethodHandle post = MethodHandles.insertArguments(FOLD_FIND_FIELD_VH, 1, boundLookup);
                post = MethodHandles.insertArguments(post, 4, Boolean.valueOf(isStatic));
                return RewindHooks.registerWrappedMethodHandle(MethodHandles.foldArguments(post, mh), mh);
            }
        }
        if ("unreflectVarHandle".equals(name)) {
            if (boundLookup == null && mh.type().parameterCount() == 2) {
                MethodHandle curr = mh;
                if (FILTER_UNREFLECT_FIELD_PRE != null) {
                    curr = MethodHandles.filterArguments(curr, 1, FILTER_UNREFLECT_FIELD_PRE);
                }
                if (FOLD_UNREFLECT_VH != null) {
                    curr = MethodHandles.foldArguments(FOLD_UNREFLECT_VH, curr);
                }
                return RewindHooks.registerWrappedMethodHandle(curr, mh);
            }
            if (boundLookup != null && mh.type().parameterCount() == 1) {
                MethodHandle curr = mh;
                if (FILTER_UNREFLECT_FIELD_PRE != null) {
                    curr = MethodHandles.filterArguments(curr, 0, FILTER_UNREFLECT_FIELD_PRE);
                }
                if (FOLD_UNREFLECT_VH != null) {
                    MethodHandle post = MethodHandles.insertArguments(FOLD_UNREFLECT_VH, 1, boundLookup);
                    curr = MethodHandles.foldArguments(post, curr);
                }
                return RewindHooks.registerWrappedMethodHandle(curr, mh);
            }
        }
        return mh;
    }

    private static MethodHandle wrapMethodHandlesStaticMethod(MethodHandle mh, String name) {
        if (mh == null || name == null) {
            return mh;
        }
        if (("varHandleInvoker".equals(name) || "varHandleExactInvoker".equals(name))
                && FOLD_VARHANDLE_INVOKER != null && mh.type().parameterCount() == 2) {
            boolean exact = "varHandleExactInvoker".equals(name);
            MethodHandle post = MethodHandles.insertArguments(FOLD_VARHANDLE_INVOKER, 3, Boolean.valueOf(exact));
            return RewindHooks.registerWrappedMethodHandle(MethodHandles.foldArguments(post, mh), mh);
        }
        if ("arrayElementVarHandle".equals(name) && FILTER_ARRAY_ELEMENT_VH != null) {
            return RewindHooks.registerWrappedMethodHandle(
                    MethodHandles.filterReturnValue(mh, FILTER_ARRAY_ELEMENT_VH), mh);
        }
        if ("byteArrayViewVarHandle".equals(name)
                && FOLD_BYTE_ARRAY_VIEW_VH != null && mh.type().parameterCount() == 2) {
            return RewindHooks.registerWrappedMethodHandle(
                    MethodHandles.foldArguments(FOLD_BYTE_ARRAY_VIEW_VH, mh), mh);
        }
        if ("byteBufferViewVarHandle".equals(name)
                && FOLD_BYTE_BUFFER_VIEW_VH != null && mh.type().parameterCount() == 2) {
            return RewindHooks.registerWrappedMethodHandle(
                    MethodHandles.foldArguments(FOLD_BYTE_BUFFER_VIEW_VH, mh), mh);
        }
        return mh;
    }

    private static MethodHandle wrapConstantBootstrapsMethod(MethodHandle mh, String name) {
        if (mh == null || name == null) {
            return mh;
        }
        if (("staticFieldVarHandle".equals(name) || "fieldVarHandle".equals(name))
                && FOLD_CB_FIELD_VH != null && mh.type().parameterCount() == 5) {
            boolean isStatic = "staticFieldVarHandle".equals(name);
            MethodHandle post = MethodHandles.insertArguments(FOLD_CB_FIELD_VH, 6, Boolean.valueOf(isStatic));
            return RewindHooks.registerWrappedMethodHandle(MethodHandles.foldArguments(post, mh), mh);
        }
        if ("arrayVarHandle".equals(name) && FILTER_ARRAY_ELEMENT_VH != null) {
            return RewindHooks.registerWrappedMethodHandle(
                    MethodHandles.filterReturnValue(mh, FILTER_ARRAY_ELEMENT_VH), mh);
        }
        return mh;
    }

    /**
     * Whether a {@code VarHandle.compareAndExchange*} witness matches {@code expected} under JVM semantics:
     * reference identity for reference variables, raw-bit equality for {@code float}/{@code double}, and
     * underlying primitive equality for integral/{@code boolean}/{@code char} variables.
     */
    static boolean varHandleExchangeSucceeded(Object vh, Object witness, Object expected) {
        return varHandleExchangeSucceeded(vh, witness, RewindScheduler.UNKNOWN_OLD_VALUE, expected);
    }

    /**
     * N-JVM-07 / N-JVM-04: prefers {@code preOpNative} (captured directly in {@code vh.varType()} before the
     * exchange) when available; otherwise rejects lossy float/double witnesses for integral fields so a failed
     * widened exchange can never synthesize a phantom write.
     */
    static boolean varHandleExchangeSucceeded(
            Object vh, Object witness, Object preOpNative, Object expected) {
        Object losslessWitness = normalizeWitnessValue(vh, witness);
        Object effectiveWitness = (losslessWitness != RewindScheduler.UNKNOWN_OLD_VALUE)
                ? losslessWitness
                : preOpNative;
        if (effectiveWitness == RewindScheduler.UNKNOWN_OLD_VALUE) {
            return false;
        }
        if (!(vh instanceof VarHandle)) {
            return effectiveWitness == expected;
        }
        Class<?> varType = ((VarHandle) vh).varType();
        if (!varType.isPrimitive()) {
            return effectiveWitness == expected;
        }
        if (effectiveWitness == null || expected == null) {
            return false;
        }
        if (varType == float.class) {
            Float wf = toFloatWitnessLossless(effectiveWitness);
            Float ef = toFloat(expected);
            return wf != null && ef != null
                    && Float.floatToRawIntBits(wf.floatValue()) == Float.floatToRawIntBits(ef.floatValue());
        }
        if (varType == double.class) {
            Double wd = toDouble(effectiveWitness);
            Double ed = toDouble(expected);
            return wd != null && ed != null
                    && Double.doubleToRawLongBits(wd.doubleValue()) == Double.doubleToRawLongBits(ed.doubleValue());
        }
        if (varType == boolean.class) {
            return effectiveWitness instanceof Boolean && expected instanceof Boolean
                    && ((Boolean) effectiveWitness).booleanValue() == ((Boolean) expected).booleanValue();
        }
        if (varType == char.class) {
            if (effectiveWitness instanceof Float || effectiveWitness instanceof Double) {
                return false;
            }
            Character wc = toCharFromWitness(effectiveWitness);
            return wc != null && expected instanceof Character
                    && wc.charValue() == ((Character) expected).charValue();
        }
        if (varType == byte.class) {
            if (!(effectiveWitness instanceof Byte || effectiveWitness instanceof Short
                    || effectiveWitness instanceof Integer || effectiveWitness instanceof Long)
                    || !(expected instanceof Byte)) {
                return false;
            }
            return ((Number) effectiveWitness).longValue() == (long) ((Byte) expected).byteValue();
        }
        if (varType == short.class) {
            if (!(effectiveWitness instanceof Short || effectiveWitness instanceof Byte
                    || effectiveWitness instanceof Integer || effectiveWitness instanceof Long)
                    || !(expected instanceof Short || expected instanceof Byte)) {
                return false;
            }
            return ((Number) effectiveWitness).longValue() == (long) ((Number) expected).shortValue();
        }
        if (varType == int.class) {
            Integer ei = toInt(expected);
            if (ei == null) {
                return false;
            }
            if (effectiveWitness instanceof Integer) {
                return ((Integer) effectiveWitness).intValue() == ei.intValue();
            }
            if (effectiveWitness instanceof Long) {
                return ((Long) effectiveWitness).longValue() == (long) ei.intValue();
            }
            // N-JVM-07: never infer an int exchange succeeded from a lossy float (or float/double without native check).
            if (effectiveWitness instanceof Double) {
                double wd = ((Double) effectiveWitness).doubleValue();
                return wd == (double) ei.intValue() && ((int) wd) == ei.intValue();
            }
            return false;
        }
        if (varType == long.class) {
            Long el = toLong(expected);
            if (el == null) {
                return false;
            }
            if (effectiveWitness instanceof Long) {
                return ((Long) effectiveWitness).longValue() == el.longValue();
            }
            // N-JVM-07: both float and double can lose precision on long -> never infer success when preOpNative missing.
            return false;
        }
        return effectiveWitness == expected;
    }

    static Object normalizeVarHandleValue(Object vh, Object value) {
        if (value == RewindScheduler.UNKNOWN_OLD_VALUE || !(vh instanceof VarHandle)) {
            return RewindScheduler.UNKNOWN_OLD_VALUE;
        }
        Class<?> varType = ((VarHandle) vh).varType();
        if (!varType.isPrimitive()) {
            return value;
        }
        if (value == null) {
            return RewindScheduler.UNKNOWN_OLD_VALUE;
        }
        if (varType == boolean.class) {
            return value instanceof Boolean ? value : RewindScheduler.UNKNOWN_OLD_VALUE;
        }
        if (varType == byte.class) {
            return value instanceof Byte ? value : RewindScheduler.UNKNOWN_OLD_VALUE;
        }
        if (varType == short.class) {
            if (value instanceof Short) return value;
            if (value instanceof Byte) return Short.valueOf(((Byte) value).shortValue());
            return RewindScheduler.UNKNOWN_OLD_VALUE;
        }
        if (varType == char.class) {
            return value instanceof Character ? value : RewindScheduler.UNKNOWN_OLD_VALUE;
        }
        if (varType == int.class) {
            Integer i = toInt(value);
            return i != null ? i : RewindScheduler.UNKNOWN_OLD_VALUE;
        }
        if (varType == long.class) {
            Long l = toLong(value);
            return l != null ? l : RewindScheduler.UNKNOWN_OLD_VALUE;
        }
        if (varType == float.class) {
            Float f = toFloat(value);
            return f != null ? f : RewindScheduler.UNKNOWN_OLD_VALUE;
        }
        if (varType == double.class) {
            Double d = toDouble(value);
            return d != null ? d : RewindScheduler.UNKNOWN_OLD_VALUE;
        }
        return RewindScheduler.UNKNOWN_OLD_VALUE;
    }

    static Object computeUpdateValue(
            Object vh, String methodName, Object c0, Object c1, Object witness, Object operand) {
        if (!(vh instanceof VarHandle) || methodName == null) {
            return RewindScheduler.UNKNOWN_OLD_VALUE;
        }
        if (methodName.startsWith("getAndSet")) {
            return normalizeVarHandleValue(vh, operand);
        }
        Class<?> varType = ((VarHandle) vh).varType();
        if (!varType.isPrimitive()) {
            return RewindScheduler.UNKNOWN_OLD_VALUE;
        }
        Object oldNative = extractLosslessWitness(varType, witness);
        if (oldNative == RewindScheduler.UNKNOWN_OLD_VALUE) {
            // Void return (N-JVM-04) or lossy witness (e.g., (float) intVh.getAndAdd): read post-op when tracking stale values.
            if (RewindHooks.STALE_READS_ACTIVE) {
                return RewindVarHandles.readPlain(vh, c0, c1);
            }
            return RewindScheduler.UNKNOWN_OLD_VALUE;
        }
        boolean isAdd = methodName.startsWith("getAndAdd");
        boolean isOr = methodName.startsWith("getAndBitwiseOr");
        boolean isAnd = methodName.startsWith("getAndBitwiseAnd");
        boolean isXor = methodName.startsWith("getAndBitwiseXor");
        if (!isAdd && !isOr && !isAnd && !isXor) {
            return RewindScheduler.UNKNOWN_OLD_VALUE;
        }
        if (varType == boolean.class) {
            if (isAdd || !(oldNative instanceof Boolean) || !(operand instanceof Boolean)) {
                return RewindScheduler.UNKNOWN_OLD_VALUE;
            }
            boolean a = ((Boolean) oldNative).booleanValue();
            boolean b = ((Boolean) operand).booleanValue();
            return Boolean.valueOf(isOr ? (a | b) : isAnd ? (a & b) : (a ^ b));
        }
        if (varType == float.class) {
            if (!isAdd) {
                return RewindScheduler.UNKNOWN_OLD_VALUE;
            }
            Float fOp = toFloat(operand);
            return fOp != null ? Float.valueOf(((Float) oldNative).floatValue() + fOp.floatValue())
                    : RewindScheduler.UNKNOWN_OLD_VALUE;
        }
        if (varType == double.class) {
            if (!isAdd) {
                return RewindScheduler.UNKNOWN_OLD_VALUE;
            }
            Double dOp = toDouble(operand);
            return dOp != null ? Double.valueOf(((Double) oldNative).doubleValue() + dOp.doubleValue())
                    : RewindScheduler.UNKNOWN_OLD_VALUE;
        }
        if (varType == int.class) {
            Integer iOp = toInt(operand);
            if (iOp == null) {
                return RewindScheduler.UNKNOWN_OLD_VALUE;
            }
            int a = ((Integer) oldNative).intValue();
            int b = iOp.intValue();
            return Integer.valueOf(isAdd ? (a + b) : isOr ? (a | b) : isAnd ? (a & b) : (a ^ b));
        }
        if (varType == long.class) {
            Long lOp = toLong(operand);
            if (lOp == null) {
                return RewindScheduler.UNKNOWN_OLD_VALUE;
            }
            long a = ((Long) oldNative).longValue();
            long b = lOp.longValue();
            return Long.valueOf(isAdd ? (a + b) : isOr ? (a | b) : isAnd ? (a & b) : (a ^ b));
        }
        if (varType == byte.class) {
            if (!(operand instanceof Byte)) {
                return RewindScheduler.UNKNOWN_OLD_VALUE;
            }
            int a = ((Byte) oldNative).byteValue();
            int b = ((Byte) operand).byteValue();
            return Byte.valueOf((byte) (isAdd ? (a + b) : isOr ? (a | b) : isAnd ? (a & b) : (a ^ b)));
        }
        if (varType == short.class) {
            if (!(operand instanceof Short || operand instanceof Byte)) {
                return RewindScheduler.UNKNOWN_OLD_VALUE;
            }
            int a = ((Short) oldNative).shortValue();
            int b = ((Number) operand).shortValue();
            return Short.valueOf((short) (isAdd ? (a + b) : isOr ? (a | b) : isAnd ? (a & b) : (a ^ b)));
        }
        if (varType == char.class) {
            if (!(operand instanceof Character)) {
                return RewindScheduler.UNKNOWN_OLD_VALUE;
            }
            int a = ((Character) oldNative).charValue();
            int b = ((Character) operand).charValue();
            return Character.valueOf((char) (isAdd ? (a + b) : isOr ? (a | b) : isAnd ? (a & b) : (a ^ b)));
        }
        return RewindScheduler.UNKNOWN_OLD_VALUE;
    }

    static Object normalizeWitnessValue(Object vh, Object witness) {
        if (witness == RewindScheduler.UNKNOWN_OLD_VALUE || !(vh instanceof VarHandle)) {
            return RewindScheduler.UNKNOWN_OLD_VALUE;
        }
        Class<?> varType = ((VarHandle) vh).varType();
        if (!varType.isPrimitive()) {
            return witness;
        }
        return extractLosslessWitness(varType, witness);
    }

    private static Object extractLosslessWitness(Class<?> varType, Object witness) {
        if (witness == null || witness == RewindScheduler.UNKNOWN_OLD_VALUE) {
            return RewindScheduler.UNKNOWN_OLD_VALUE;
        }
        if (varType == boolean.class) {
            return witness instanceof Boolean ? witness : RewindScheduler.UNKNOWN_OLD_VALUE;
        }
        if (varType == byte.class) {
            if (witness instanceof Float || witness instanceof Double || !(witness instanceof Number)) {
                return RewindScheduler.UNKNOWN_OLD_VALUE;
            }
            long v = ((Number) witness).longValue();
            byte b = (byte) v;
            return ((long) b) == v ? Byte.valueOf(b) : RewindScheduler.UNKNOWN_OLD_VALUE;
        }
        if (varType == short.class) {
            if (witness instanceof Float || witness instanceof Double || !(witness instanceof Number)) {
                return RewindScheduler.UNKNOWN_OLD_VALUE;
            }
            long v = ((Number) witness).longValue();
            short s = (short) v;
            return ((long) s) == v ? Short.valueOf(s) : RewindScheduler.UNKNOWN_OLD_VALUE;
        }
        if (varType == char.class) {
            if (witness instanceof Character) {
                return witness;
            }
            if (witness instanceof Float || witness instanceof Double || !(witness instanceof Number)) {
                return RewindScheduler.UNKNOWN_OLD_VALUE;
            }
            long v = ((Number) witness).longValue();
            char c = (char) v;
            return ((long) c) == v ? Character.valueOf(c) : RewindScheduler.UNKNOWN_OLD_VALUE;
        }
        if (varType == int.class) {
            if (witness instanceof Integer) {
                return witness;
            }
            if (witness instanceof Long) {
                long v = ((Long) witness).longValue();
                int iv = (int) v;
                return ((long) iv) == v ? Integer.valueOf(iv) : RewindScheduler.UNKNOWN_OLD_VALUE;
            }
            if (witness instanceof Double) {
                double d = ((Double) witness).doubleValue();
                int iv = (int) d;
                return ((double) iv) == d ? Integer.valueOf(iv) : RewindScheduler.UNKNOWN_OLD_VALUE;
            }
            return RewindScheduler.UNKNOWN_OLD_VALUE;
        }
        if (varType == long.class) {
            return witness instanceof Long ? witness : RewindScheduler.UNKNOWN_OLD_VALUE;
        }
        if (varType == float.class) {
            Float wf = toFloatWitnessLossless(witness);
            return wf != null ? wf : RewindScheduler.UNKNOWN_OLD_VALUE;
        }
        if (varType == double.class) {
            return witness instanceof Double ? witness : RewindScheduler.UNKNOWN_OLD_VALUE;
        }
        return RewindScheduler.UNKNOWN_OLD_VALUE;
    }

    private static Character toCharFromWitness(Object v) {
        if (v instanceof Character) {
            return (Character) v;
        }
        if (v instanceof Integer || v instanceof Long) {
            return Character.valueOf((char) ((Number) v).intValue());
        }
        return null;
    }

    private static Float toFloatWitnessLossless(Object v) {
        if (v instanceof Float) {
            return (Float) v;
        }
        if (v instanceof Double) {
            double d = ((Double) v).doubleValue();
            float f = (float) d;
            if (Double.isNaN(d) || ((double) f) == d) {
                return Float.valueOf(f);
            }
            return null;
        }
        return null;
    }

    private static Integer toInt(Object v) {
        if (v instanceof Integer || v instanceof Short || v instanceof Byte) {
            return Integer.valueOf(((Number) v).intValue());
        }
        if (v instanceof Character) {
            return Integer.valueOf(((Character) v).charValue());
        }
        return null;
    }

    private static Long toLong(Object v) {
        if (v instanceof Long || v instanceof Integer || v instanceof Short || v instanceof Byte) {
            return Long.valueOf(((Number) v).longValue());
        }
        if (v instanceof Character) {
            return Long.valueOf(((Character) v).charValue());
        }
        return null;
    }

    private static Float toFloat(Object v) {
        if (v instanceof Float) {
            return (Float) v;
        }
        if (v instanceof Long || v instanceof Integer || v instanceof Short || v instanceof Byte) {
            return Float.valueOf(((Number) v).floatValue());
        }
        if (v instanceof Character) {
            return Float.valueOf((float) ((Character) v).charValue());
        }
        return null;
    }

    private static Double toDouble(Object v) {
        if (v instanceof Double) {
            return (Double) v;
        }
        if (v instanceof Float || v instanceof Long || v instanceof Integer
                || v instanceof Short || v instanceof Byte) {
            return Double.valueOf(((Number) v).doubleValue());
        }
        if (v instanceof Character) {
            return Double.valueOf((double) ((Character) v).charValue());
        }
        return null;
    }

    /**
     * Whether the weak CAS {@code name} with {@code args} (coordinates, expected, new; boxed) at a call site of type
     * {@code descriptor} would complete without throwing: access mode supported, call-site type accepted (exact
     * handles: identical; others: primitives identical, references satisfied by the actual values), coordinates
     * valid (a plain read of the same location succeeds), array covariance respected, and both values assignable to
     * the variable type.
     */
    static boolean weakCasLegal(Object vh, Object[] args, String name, String descriptor) {
        if (!(vh instanceof VarHandle) || name == null || descriptor == null) {
            return false;
        }
        VarHandle h = (VarHandle) vh;
        try {
            VarHandle.AccessMode mode = VarHandle.AccessMode.valueFromMethodName(name);
            if (!h.isAccessModeSupported(mode) || !h.isAccessModeSupported(VarHandle.AccessMode.GET)) {
                return false;
            }
            MethodType amt = h.accessModeType(mode);
            int n = amt.parameterCount();
            if (n < 2 || args.length != n) {
                return false;
            }
            if (!amt.toMethodDescriptorString().equals(descriptor)) {
                if (hasInvokeExactBehavior(h)) {
                    return false;
                }
                List<String> callSite = parameterDescriptors(descriptor);
                if (callSite == null || callSite.size() != n) {
                    return false;
                }
                for (int i = 0; i < n; i++) {
                    Class<?> p = amt.parameterType(i);
                    if (p.isPrimitive()) {
                        if (!primitiveDescriptor(p).equals(callSite.get(i))) {
                            return false;
                        }
                    } else if (args[i] != null && !p.isInstance(args[i])) {
                        return false;
                    }
                }
            }
            Class<?> varType = h.varType();
            if (!varType.isPrimitive()) {
                for (int i = n - 2; i < n; i++) {
                    if (args[i] != null && !varType.isInstance(args[i])) {
                        return false;
                    }
                }
            }
            if (n >= 4 && h.coordinateTypes().size() == 2 && h.coordinateTypes().get(0).isArray()
                    && args[0] != null && args[0].getClass().isArray()) {
                Class<?> componentType = args[0].getClass().getComponentType();
                if (componentType != null && !componentType.isPrimitive()) {
                    Object newValue = args[n - 1];
                    if (newValue != null && !componentType.isInstance(newValue)) {
                        return false;
                    }
                }
            }
            h.toMethodHandle(VarHandle.AccessMode.GET).invokeWithArguments(Arrays.copyOf(args, n - 2));
            return true;
        } catch (Throwable t) {
            return false;
        }
    }

    private static boolean hasInvokeExactBehavior(VarHandle h) {
        if (HAS_INVOKE_EXACT_BEHAVIOR == null) {
            return false;
        }
        try {
            return Boolean.TRUE.equals(HAS_INVOKE_EXACT_BEHAVIOR.invoke(h));
        } catch (Throwable t) {
            return true; // cannot tell: treat as exact (no injection)
        }
    }

    private static String primitiveDescriptor(Class<?> p) {
        if (p == int.class) return "I";
        if (p == long.class) return "J";
        if (p == boolean.class) return "Z";
        if (p == byte.class) return "B";
        if (p == short.class) return "S";
        if (p == char.class) return "C";
        if (p == float.class) return "F";
        if (p == double.class) return "D";
        return "V";
    }

    /** Parameter descriptors of a method descriptor, or null when malformed. */
    static List<String> parameterDescriptors(String descriptor) {
        if (!descriptor.startsWith("(")) {
            return null;
        }
        List<String> out = new ArrayList<>();
        int i = 1;
        while (i < descriptor.length() && descriptor.charAt(i) != ')') {
            int start = i;
            while (i < descriptor.length() && descriptor.charAt(i) == '[') {
                i++;
            }
            if (i >= descriptor.length()) {
                return null;
            }
            if (descriptor.charAt(i) == 'L') {
                int semi = descriptor.indexOf(';', i);
                if (semi < 0) {
                    return null;
                }
                i = semi + 1;
            } else {
                i++;
            }
            out.add(descriptor.substring(start, i));
        }
        return i < descriptor.length() ? out : null;
    }
}
