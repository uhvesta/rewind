package dev.rewind.rt;

import java.lang.invoke.MethodHandle;
import java.lang.invoke.MethodHandles;
import java.lang.invoke.MethodType;
import java.lang.invoke.VarHandle;
import java.lang.ref.Cleaner;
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

    private RewindJava9Hooks() {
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
        if (mh == null || VARHANDLE_INVOKER_FILTER == null
                || !RewindVarHandleSupport.isMutatingAccessMode(accessMode)) {
            return mh;
        }
        MethodHandle filter = MethodHandles.insertArguments(
                VARHANDLE_INVOKER_FILTER, 1, accessMode, type, Boolean.valueOf(exact));
        return MethodHandles.filterArguments(mh, 0, filter);
    }

    public static SubmissionPublisher<?> newSubmissionPublisher() {
        return new SubmissionPublisher<>(RewindHooks.forkJoinCommonPool(), Flow.defaultBufferSize());
    }

    public static MethodHandle varHandleToMethodHandle(VarHandle vh, VarHandle.AccessMode accessMode) {
        MethodHandle mh = vh.toMethodHandle(accessMode);
        RewindVarHandles.onToMethodHandle(vh, accessMode);
        return mh;
    }

    public static MethodHandle varHandleInvoker(VarHandle.AccessMode accessMode, MethodType type) {
        MethodHandle mh = MethodHandles.varHandleInvoker(accessMode, type);
        return wrapVarHandleInvoker(mh, accessMode, type, false);
    }

    public static MethodHandle varHandleExactInvoker(VarHandle.AccessMode accessMode, MethodType type) {
        MethodHandle mh = MethodHandles.varHandleExactInvoker(accessMode, type);
        return wrapVarHandleInvoker(mh, accessMode, type, true);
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
