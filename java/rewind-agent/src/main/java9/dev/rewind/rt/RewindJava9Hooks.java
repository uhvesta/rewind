package dev.rewind.rt;

import java.lang.invoke.MethodHandle;
import java.lang.invoke.MethodHandles;
import java.lang.invoke.MethodType;
import java.lang.invoke.VarHandle;
import java.lang.ref.Cleaner;
import java.lang.reflect.Field;
import java.nio.ByteOrder;
import java.util.Arrays;
import java.util.Comparator;
import java.util.List;
import java.util.ServiceLoader;
import java.util.concurrent.Flow;
import java.util.concurrent.SubmissionPublisher;
import java.util.concurrent.ThreadFactory;
import java.util.stream.Collectors;
import java.util.stream.Stream;

/**
 * Java 9+ MRJAR hook entry points whose signatures reference Java 9+ JDK types.
 */
public final class RewindJava9Hooks {

    private static final Object[] EMPTY_ARGS = new Object[0];
    private static final MethodHandle DISPATCH_WRAPPED_VH = resolveDispatchWrappedVarHandle();
    private static final MethodHandle VH_WITH_INVOKE_EXACT = resolveVarHandleBehavior("withInvokeExactBehavior");
    private static final MethodHandle VH_WITH_INVOKE = resolveVarHandleBehavior("withInvokeBehavior");

    private RewindJava9Hooks() {
    }

    private static MethodHandle resolveVarHandleBehavior(String name) {
        try {
            return MethodHandles.publicLookup().findVirtual(
                    VarHandle.class, name, MethodType.methodType(VarHandle.class));
        } catch (Throwable t) {
            return null;
        }
    }

    private static MethodHandle resolveDispatchWrappedVarHandle() {
        try {
            return MethodHandles.lookup().findStatic(
                    RewindJava9Hooks.class,
                    "dispatchWrappedVarHandle",
                    MethodType.methodType(
                            Object.class,
                            VarHandle.class,
                            VarHandle.AccessMode.class,
                            MethodType.class,
                            boolean.class,
                            boolean.class,
                            MethodHandle.class,
                            MethodType.class,
                            Object[].class));
        } catch (Throwable t) {
            return null;
        }
    }

    @SuppressWarnings("unused")
    private static Object dispatchWrappedVarHandle(
            VarHandle boundVh,
            VarHandle.AccessMode mode,
            MethodType declaredType,
            boolean exact,
            boolean fromToMethodHandle,
            MethodHandle mhBoxed,
            MethodType origType,
            Object[] args) throws Throwable {
        Object[] safeArgs = args != null ? args : EMPTY_ARGS;
        VarHandle vh;
        int coordStart;
        if (boundVh != null) {
            vh = boundVh;
            coordStart = 0;
        } else {
            if (safeArgs.length < 1 || !(safeArgs[0] instanceof VarHandle)) {
                return mhBoxed.invokeExact(safeArgs);
            }
            vh = (VarHandle) safeArgs[0];
            coordStart = 1;
        }

        if (RewindStaticUndoLog.ACTIVE) {
            if (fromToMethodHandle) {
                RewindVarHandles.onToMethodHandle(vh, mode);
            } else {
                RewindVarHandles.onVarHandleInvoker(vh, mode, declaredType, exact);
            }
        }

        String methodName = mode.methodName();
        boolean schedActive = RewindScheduler.isActive();
        if (!schedActive) {
            return mhBoxed.invokeExact(safeArgs);
        }

        String callerLoc = RewindHooks.resolveCallerLoc(null, 0);
        if (!RewindVarHandles.tracking()) {
            RewindHooks.onVarHandleAccess("java/lang/invoke/VarHandle", methodName, callerLoc, -1);
            return mhBoxed.invokeExact(safeArgs);
        }

        boolean weak = methodName.startsWith("weakCompareAndSet")
                && origType.returnType() == boolean.class;
        boolean exchange = methodName.startsWith("compareAndExchange");
        boolean cas = methodName.startsWith("weakCompareAndSet") || "compareAndSet".equals(methodName);
        boolean update = methodName.startsWith("getAnd");
        boolean write = methodName.startsWith("set");
        boolean read = !write && !cas && !exchange && !update;
        boolean acquireHb = !write && !methodName.endsWith("Opaque") && !methodName.endsWith("Plain")
                && !methodName.endsWith("Release") && !"get".equals(methodName);
        boolean releaseHb = !read && !methodName.endsWith("Opaque") && !methodName.endsWith("Plain")
                && !methodName.endsWith("Acquire") && !"set".equals(methodName);

        int trailing = read ? 0 : (cas || exchange) ? 2 : 1;
        List<Class<?>> coordTypes = vh.coordinateTypes();
        int expectedCoords = coordTypes.size();
        int coordCount = (safeArgs.length - coordStart) - trailing;
        if (coordCount != expectedCoords) {
            if (weak) {
                RewindVarHandles.weakCasAccess("java/lang/invoke/VarHandle", methodName, callerLoc, -1);
            } else {
                RewindHooks.onVarHandleAccess("java/lang/invoke/VarHandle", methodName, callerLoc, -1);
            }
            return mhBoxed.invokeExact(safeArgs);
        }

        Object c0 = (coordCount == 1 || coordCount == 2) && !coordTypes.get(0).isPrimitive()
                ? safeArgs[coordStart] : null;
        Object c1 = coordCount == 2 ? safeArgs[coordStart + 1]
                : (coordCount == 1 && coordTypes.get(0).isPrimitive() ? safeArgs[coordStart] : null);
        MethodType vhCallType = boundVh != null ? origType : origType.dropParameterTypes(0, 1);
        boolean modeSupported = vh.isAccessModeSupported(mode);
        boolean typeCompatible = modeSupported
                && RewindVarHandleSupport.isInvokerTypeCompatible(vh, mode, vhCallType, exact);

        if (weak) {
            Object[] vhArgs = coordStart == 0
                    ? safeArgs
                    : Arrays.copyOfRange(safeArgs, coordStart, safeArgs.length);
            if (typeCompatible
                    && RewindVarHandles.weakCasLegal(
                            vh, vhArgs, "java/lang/invoke/VarHandle", methodName, vhCallType.toMethodDescriptorString())) {
                if (RewindHooks.shouldInjectWeakCasBefore(
                        "java/lang/invoke/VarHandle", methodName, callerLoc, -1)) {
                    return Boolean.FALSE;
                }
            } else {
                RewindVarHandles.weakCasAccess("java/lang/invoke/VarHandle", methodName, callerLoc, -1);
            }
        } else {
            RewindHooks.onVarHandleAccess("java/lang/invoke/VarHandle", methodName, callerLoc, -1);
        }

        boolean canPreRead = !read
                && typeCompatible
                && (coordCount == 0 || coordTypes.get(0).isPrimitive() || c0 != null);
        Object oldVal = RewindScheduler.UNKNOWN_OLD_VALUE;
        if (canPreRead) {
            oldVal = write
                    ? RewindVarHandles.captureOld(vh, c0, c1)
                    : RewindVarHandles.captureNative(vh, c0, c1);
        }

        Object result = mhBoxed.invokeExact(safeArgs);

        boolean voidReturn = origType.returnType() == void.class;
        if (!write && (read || acquireHb)) {
            Object actualForRead = voidReturn
                    ? (read ? RewindScheduler.UNKNOWN_OLD_VALUE : oldVal)
                    : result;
            Object maybeStale = RewindVarHandles.varHandleMaybeStaleObject(
                    vh, c0, c1, actualForRead, methodName, acquireHb, callerLoc, -1);
            if (read && !voidReturn) {
                result = coerceReturnValue(origType.returnType(), maybeStale, result);
            }
        }
        if (!read) {
            int expectedIdx = coordStart + coordCount;
            Object expectedArg = (cas || exchange) ? safeArgs[expectedIdx] : null;
            Object operandArg = safeArgs[safeArgs.length - 1];
            boolean wrote = true;
            if (cas) {
                wrote = !voidReturn
                        ? Boolean.TRUE.equals(result)
                        : RewindVarHandles.varHandleExchangeSucceeded(
                                vh, RewindScheduler.UNKNOWN_OLD_VALUE, oldVal, expectedArg);
            } else if (exchange) {
                Object witness = voidReturn ? RewindScheduler.UNKNOWN_OLD_VALUE : result;
                wrote = RewindVarHandles.varHandleExchangeSucceeded(vh, witness, oldVal, expectedArg);
            }
            if (wrote) {
                Object recordedOld;
                Object recordedNew;
                if (write) {
                    recordedOld = oldVal;
                    recordedNew = RewindVarHandles.normalizeValue(vh, operandArg);
                } else if (cas) {
                    recordedOld = (oldVal != RewindScheduler.UNKNOWN_OLD_VALUE) ? oldVal : expectedArg;
                    recordedNew = RewindVarHandles.normalizeValue(vh, operandArg);
                } else {
                    Object witnessBoxed = voidReturn ? RewindScheduler.UNKNOWN_OLD_VALUE : result;
                    recordedOld = RewindVarHandles.resolveOldValue(vh, oldVal, witnessBoxed);
                    recordedNew = exchange
                            ? RewindVarHandles.normalizeValue(vh, operandArg)
                            : RewindVarHandles.computeUpdateNewValue(
                                    vh, methodName, c0, c1, recordedOld, operandArg);
                }
                RewindVarHandles.varHandleRecordWrite(
                        vh, c0, c1, recordedOld, recordedNew, methodName, releaseHb, callerLoc, -1);
            }
        }
        return result;
    }

    private static Object coerceReturnValue(Class<?> retType, Object candidate, Object fallback) {
        if (retType == void.class) {
            return null;
        }
        if (!retType.isPrimitive()) {
            return (candidate == null || retType.isInstance(candidate)) ? candidate : fallback;
        }
        if (retType == int.class) return candidate instanceof Integer ? candidate : fallback;
        if (retType == long.class) return candidate instanceof Long ? candidate : fallback;
        if (retType == boolean.class) return candidate instanceof Boolean ? candidate : fallback;
        if (retType == byte.class) return candidate instanceof Byte ? candidate : fallback;
        if (retType == short.class) return candidate instanceof Short ? candidate : fallback;
        if (retType == char.class) return candidate instanceof Character ? candidate : fallback;
        if (retType == float.class) return candidate instanceof Float ? candidate : fallback;
        if (retType == double.class) return candidate instanceof Double ? candidate : fallback;
        return fallback;
    }

    private static MethodHandle wrapVarHandleMethodHandle(
            MethodHandle mh,
            VarHandle boundVh,
            VarHandle.AccessMode mode,
            MethodType declaredType,
            boolean exact,
            boolean fromToMethodHandle) {
        if (mh == null || mode == null || DISPATCH_WRAPPED_VH == null) {
            return mh;
        }
        try {
            MethodType origType = mh.type();
            int n = origType.parameterCount();
            MethodHandle mhBoxed = mh.asSpreader(Object[].class, n)
                    .asType(MethodType.methodType(Object.class, Object[].class));
            MethodHandle dispatcher = MethodHandles.insertArguments(
                    DISPATCH_WRAPPED_VH,
                    0,
                    boundVh,
                    mode,
                    declaredType,
                    Boolean.valueOf(exact),
                    Boolean.valueOf(fromToMethodHandle),
                    mhBoxed,
                    origType);
            MethodHandle wrapped = dispatcher.asCollector(Object[].class, n).asType(origType);
            if (mh.isVarargsCollector() && n > 0 && origType.parameterType(n - 1).isArray()) {
                wrapped = wrapped.asVarargsCollector(origType.parameterType(n - 1));
            }
            return wrapped;
        } catch (Throwable t) {
            return mh;
        }
    }

    static MethodHandle wrapToMethodHandle(
            MethodHandle mh, VarHandle vh, VarHandle.AccessMode accessMode) {
        return wrapVarHandleMethodHandle(mh, vh, accessMode, null, false, true);
    }

    static MethodHandle wrapBoundVarHandleMethod(
            MethodHandle mh, VarHandle vh, VarHandle.AccessMode accessMode, MethodType declaredType) {
        return wrapVarHandleMethodHandle(mh, vh, accessMode, declaredType, false, false);
    }

    static MethodHandle wrapVarHandleInvokerHandle(
            MethodHandle mh, VarHandle.AccessMode accessMode, MethodType type, boolean exact) {
        return wrapVarHandleMethodHandle(mh, null, accessMode, type, exact, false);
    }

    public static SubmissionPublisher<?> newSubmissionPublisher() {
        return new SubmissionPublisher<>(RewindHooks.forkJoinCommonPool(), Flow.defaultBufferSize());
    }

    public static MethodHandle varHandleToMethodHandle(VarHandle vh, VarHandle.AccessMode accessMode) {
        MethodHandle mh = vh.toMethodHandle(accessMode);
        RewindVarHandles.onToMethodHandle(vh, accessMode);
        return wrapToMethodHandle(mh, vh, accessMode);
    }

    public static VarHandle varHandleWithInvokeExactBehavior(VarHandle vh) throws Throwable {
        if (VH_WITH_INVOKE_EXACT == null) {
            throw new NoSuchMethodError("VarHandle.withInvokeExactBehavior()");
        }
        VarHandle derived = (VarHandle) VH_WITH_INVOKE_EXACT.invokeExact(vh);
        RewindVarHandles.registerDerivedHandle(vh, derived);
        return derived;
    }

    public static VarHandle varHandleWithInvokeBehavior(VarHandle vh) throws Throwable {
        if (VH_WITH_INVOKE == null) {
            throw new NoSuchMethodError("VarHandle.withInvokeBehavior()");
        }
        VarHandle derived = (VarHandle) VH_WITH_INVOKE.invokeExact(vh);
        RewindVarHandles.registerDerivedHandle(vh, derived);
        return derived;
    }

    public static MethodHandle varHandleInvoker(VarHandle.AccessMode accessMode, MethodType type) {
        MethodHandle mh = MethodHandles.varHandleInvoker(accessMode, type);
        return wrapVarHandleInvokerHandle(mh, accessMode, type, false);
    }

    public static MethodHandle varHandleExactInvoker(VarHandle.AccessMode accessMode, MethodType type) {
        MethodHandle mh = MethodHandles.varHandleExactInvoker(accessMode, type);
        return wrapVarHandleInvokerHandle(mh, accessMode, type, true);
    }

    public static VarHandle afterArrayElementVarHandle(VarHandle vh) {
        RewindVarHandles.registerArrayElementHandle(vh);
        return vh;
    }

    public static VarHandle arrayElementVarHandle(Class<?> arrayClass) {
        VarHandle vh = MethodHandles.arrayElementVarHandle(arrayClass);
        RewindVarHandles.registerArrayElementHandle(vh);
        return vh;
    }

    public static VarHandle byteArrayViewVarHandle(Class<?> viewArrayClass, ByteOrder byteOrder) {
        VarHandle vh = MethodHandles.byteArrayViewVarHandle(viewArrayClass, byteOrder);
        RewindVarHandles.registerByteArrayViewHandle(vh, viewArrayClass, byteOrder);
        return vh;
    }

    public static VarHandle byteBufferViewVarHandle(Class<?> viewArrayClass, ByteOrder byteOrder) {
        VarHandle vh = MethodHandles.byteBufferViewVarHandle(viewArrayClass, byteOrder);
        RewindVarHandles.registerByteBufferViewHandle(vh, viewArrayClass, byteOrder);
        return vh;
    }

    public static VarHandle lookupFindVarHandle(
            MethodHandles.Lookup lookup, Class<?> recv, String name, Class<?> type)
            throws NoSuchFieldException, IllegalAccessException {
        VarHandle vh = lookup.findVarHandle(recv, name, type);
        RewindVarHandles.registerFieldHandle(vh, recv, name, type, false);
        return vh;
    }

    public static VarHandle lookupFindStaticVarHandle(
            MethodHandles.Lookup lookup, Class<?> recv, String name, Class<?> type)
            throws NoSuchFieldException, IllegalAccessException {
        VarHandle vh = lookup.findStaticVarHandle(recv, name, type);
        RewindVarHandles.registerFieldHandle(vh, recv, name, type, true);
        return vh;
    }

    public static VarHandle lookupUnreflectVarHandle(MethodHandles.Lookup lookup, Field field)
            throws IllegalAccessException {
        VarHandle vh = lookup.unreflectVarHandle(field);
        RewindVarHandles.registerReflectedFieldHandle(vh, field);
        return vh;
    }

    public static void afterConstantBootstrapFieldHandle(
            VarHandle vh, Class<?> declaringClass, String name, Class<?> fieldType, boolean isStatic) {
        RewindVarHandles.registerFieldHandle(vh, declaringClass, name, fieldType, isStatic);
    }

    public static Cleaner cleanerCreate() {
        return RewindCleaner.create();
    }

    public static Cleaner cleanerCreate(ThreadFactory threadFactory) {
        return RewindCleaner.create(threadFactory);
    }

    public static Cleaner.Cleanable cleanerRegister(Cleaner cleaner, Object obj, Runnable action) {
        return RewindCleaner.register(cleaner, obj, action);
    }

    public static <S> Stream<ServiceLoader.Provider<S>> serviceLoaderStream(ServiceLoader<S> loader) {
        if (!RewindScheduler.isCollectionShuffleActive()) {
            return loader.stream();
        }
        List<ServiceLoader.Provider<S>> items = loader.stream().collect(Collectors.toList());
        if (items.size() > 1) {
            items.sort(Comparator.comparing(p -> p.type().getName()));
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.shuffleCollection(items, "ServiceLoader.stream", RewindLoc.consume());
            }
        }
        return items.stream();
    }
}
