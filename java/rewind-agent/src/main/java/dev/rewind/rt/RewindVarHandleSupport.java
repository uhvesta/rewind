package dev.rewind.rt;

import java.lang.invoke.MethodHandle;
import java.lang.invoke.MethodHandles;
import java.lang.invoke.MethodType;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;

/**
 * Java 8 fallback of the VarHandle helpers of {@link RewindVarHandles}; overridden in Java 9+ (META-INF/versions/9).
 * No VarHandle exists on Java 8, so nothing here is ever asked about a real handle.
 */
final class RewindVarHandleSupport {

    private RewindVarHandleSupport() {
    }

    /** Plain read of the handle's variable at {@code coords}, or {@link RewindScheduler#UNKNOWN_OLD_VALUE}. */
    static Object readPlain(Object vh, Object[] coords) {
        return RewindScheduler.UNKNOWN_OLD_VALUE;
    }

    /** Number of coordinates of the VarHandle, or -1 if unknown / unavailable. */
    static int coordinateCount(Object vh) {
        return -1;
    }

    /** Variable type of the VarHandle, or null if unknown / unavailable. */
    static Class<?> varType(Object vh) {
        return null;
    }

    /** Whether coordinate 0 of the VarHandle is a primitive type. */
    static boolean isFirstCoordinatePrimitive(Object vh) {
        return false;
    }

    /** Whether the weak CAS {@code name} with {@code args} would complete without throwing. */
    static boolean weakCasLegal(Object vh, Object[] args, String name, String descriptor) {
        return false;
    }

    /** Whether {@code accessMode} is a mutating {@code VarHandle.AccessMode}. */
    static boolean isMutatingAccessMode(Object accessMode) {
        return false;
    }

    /** Whether {@code vh} supports {@code accessMode}. */
    static boolean isAccessModeSupported(Object vh, Object accessMode) {
        return false;
    }

    /** Whether {@code accessMode} and {@code methodType} are compatible with {@code vh} for invoker dispatch. */
    static boolean isInvokerTypeCompatible(Object vh, Object accessMode, Object methodType, boolean exact) {
        return false;
    }

    /** Whether a {@code VarHandle.compareAndExchange*} witness matches {@code expected} under JVM semantics. */
    static boolean varHandleExchangeSucceeded(Object vh, Object witness, Object expected) {
        return witness == expected;
    }

    /** Native-witness-aware {@code compareAndExchange*} check (falls back on Java 8). */
    static boolean varHandleExchangeSucceeded(
            Object vh, Object witness, Object preOpNative, Object expected) {
        Object effective = preOpNative != RewindScheduler.UNKNOWN_OLD_VALUE ? preOpNative : witness;
        return effective != RewindScheduler.UNKNOWN_OLD_VALUE && effective == expected;
    }

    /** Normalizes a value to the VarHandle's underlying variable type, or {@link RewindScheduler#UNKNOWN_OLD_VALUE}. */
    static Object normalizeVarHandleValue(Object vh, Object value) {
        return RewindScheduler.UNKNOWN_OLD_VALUE;
    }

    /** Normalizes a witness to the VarHandle's underlying native type, rejecting lossy widening conversions. */
    static Object normalizeWitnessValue(Object vh, Object witness) {
        return RewindScheduler.UNKNOWN_OLD_VALUE;
    }

    /** Computes the post-operation value for an adapted or void-return VarHandle RMW. */
    static Object computeUpdateValue(
            Object vh, String methodName, Object c0, Object c1, Object witness, Object operand) {
        return RewindScheduler.UNKNOWN_OLD_VALUE;
    }

    static MethodHandle afterLookupFindVirtual(
            MethodHandles.Lookup lookup, Class<?> refc, String name, MethodType type, MethodHandle mh) {
        return RewindHooks.wrapCommonLookupFindVirtual(lookup, refc, name, type, mh);
    }

    static MethodHandle afterLookupFindStatic(
            MethodHandles.Lookup lookup, Class<?> refc, String name, MethodType type, MethodHandle mh) {
        return RewindHooks.wrapCommonLookupFindStatic(lookup, refc, name, type, mh);
    }

    static MethodHandle afterLookupBind(
            MethodHandles.Lookup lookup, Object receiver, String name, MethodType type, MethodHandle mh) {
        return RewindHooks.wrapCommonLookupBind(lookup, receiver, name, type, mh);
    }

    static MethodHandle afterLookupUnreflect(
            MethodHandles.Lookup lookup, Method method, MethodHandle mh) {
        return RewindHooks.wrapCommonLookupUnreflect(lookup, method, mh);
    }

    static Object afterLookupFindVarHandle(
            MethodHandles.Lookup lookup, Class<?> recv, String name, Class<?> type, Object vh) {
        return vh;
    }

    static Object afterLookupFindStaticVarHandle(
            MethodHandles.Lookup lookup, Class<?> recv, String name, Class<?> type, Object vh) {
        return vh;
    }

    static Object afterLookupUnreflectVarHandle(
            MethodHandles.Lookup lookup, Field field, Object vh) {
        return vh;
    }

    static Object afterByteArrayViewVarHandle(
            Class<?> viewArrayClass, ByteOrder byteOrder, Object vh) {
        return vh;
    }

    static Object afterByteBufferViewVarHandle(
            Class<?> viewArrayClass, ByteOrder byteOrder, Object vh) {
        return vh;
    }

    static Object afterArrayElementVarHandle(Object vh) {
        return vh;
    }

    static boolean isVarHandleClass(Class<?> cls) {
        return false;
    }

    static MethodHandle afterVarHandleToMethodHandle(
            Object vh, Object accessMode, MethodHandle mh) {
        return mh;
    }

    static Object afterVarHandleBehavior(Object source, Object derived) {
        return derived;
    }

    static MethodHandle afterVarHandleInvoker(
            Object accessMode, MethodType type, boolean exact, MethodHandle mh) {
        return mh;
    }

    static long byteBufferAlignedOffset(ByteBuffer source, int pos, int unitSize) {
        return -1L;
    }
}
