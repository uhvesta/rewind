package dev.rewind.rt;

import java.lang.invoke.MethodHandle;
import java.lang.invoke.MethodHandles;
import java.lang.invoke.MethodType;
import java.lang.invoke.VarHandle;
import java.lang.ref.Cleaner;
import java.lang.reflect.Field;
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

    private static final MethodHandle VARHANDLE_INVOKER_FILTER = resolveVarHandleInvokerFilter();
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

    private static MethodHandle resolveVarHandleInvokerFilter() {
        try {
            return MethodHandles.lookup().findStatic(
                    RewindJava9Hooks.class,
                    "filterVarHandleInvokerArg",
                    MethodType.methodType(
                            VarHandle.class,
                            VarHandle.class,
                            VarHandle.AccessMode.class,
                            MethodType.class,
                            boolean.class));
        } catch (Throwable t) {
            return null;
        }
    }

    @SuppressWarnings("unused")
    private static VarHandle filterVarHandleInvokerArg(
            VarHandle vh, VarHandle.AccessMode accessMode, MethodType type, boolean exact) {
        RewindVarHandles.onVarHandleInvoker(vh, accessMode, type, exact);
        return vh;
    }

    private static MethodHandle wrapVarHandleInvoker(
            MethodHandle mh, VarHandle.AccessMode accessMode, MethodType type, boolean exact) {
        return wrapVarHandleInvokerHandle(mh, accessMode, type, exact);
    }

    static MethodHandle wrapVarHandleInvokerHandle(
            MethodHandle mh, VarHandle.AccessMode accessMode, MethodType type, boolean exact) {
        if (mh == null || VARHANDLE_INVOKER_FILTER == null
                || !RewindVarHandleSupport.isMutatingAccessMode(accessMode)) {
            return mh;
        }
        MethodHandle filter = MethodHandles.insertArguments(
                VARHANDLE_INVOKER_FILTER, 1, accessMode, type, Boolean.valueOf(exact));
        MethodHandle wrapped = MethodHandles.filterArguments(mh, 0, filter);
        if (mh.isVarargsCollector()) {
            MethodType t = wrapped.type();
            if (t.parameterCount() > 0 && t.parameterType(t.parameterCount() - 1).isArray()) {
                wrapped = wrapped.asVarargsCollector(t.parameterType(t.parameterCount() - 1));
            }
        }
        return wrapped;
    }

    public static SubmissionPublisher<?> newSubmissionPublisher() {
        return new SubmissionPublisher<>(RewindHooks.forkJoinCommonPool(), Flow.defaultBufferSize());
    }

    public static MethodHandle varHandleToMethodHandle(VarHandle vh, VarHandle.AccessMode accessMode) {
        MethodHandle mh = vh.toMethodHandle(accessMode);
        RewindVarHandles.onToMethodHandle(vh, accessMode);
        return mh;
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
        return wrapVarHandleInvoker(mh, accessMode, type, false);
    }

    public static MethodHandle varHandleExactInvoker(VarHandle.AccessMode accessMode, MethodType type) {
        MethodHandle mh = MethodHandles.varHandleExactInvoker(accessMode, type);
        return wrapVarHandleInvoker(mh, accessMode, type, true);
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
