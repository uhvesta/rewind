package dev.rewind.rt;

/**
 * Java 9+ MRJAR stack-frame caller lookup backed by {@link StackWalker}.
 */
public final class RewindStackWalker {

    private static final StackWalker STACK_WALKER = StackWalker.getInstance();
    private static final StackWalker CLASS_WALKER = createClassWalker();

    private static StackWalker createClassWalker() {
        try {
            return StackWalker.getInstance(StackWalker.Option.RETAIN_CLASS_REFERENCE);
        } catch (Throwable t) {
            return null;
        }
    }

    private RewindStackWalker() {
    }

    public static Class<?> findUserCallerClass() {
        if (CLASS_WALKER == null) {
            return null;
        }
        try {
            return CLASS_WALKER.walk(frames -> frames
                    .map(StackWalker.StackFrame::getDeclaringClass)
                    .filter(c -> {
                        String cls = c.getName();
                        return !cls.startsWith("dev.rewind.rt.")
                                || cls.endsWith("Test")
                                || cls.contains("Test$");
                    })
                    .findFirst()
                    .orElse(null));
        } catch (Throwable ignored) {
            return null;
        }
    }

    public static String findLockCallerLoc() {
        return STACK_WALKER.walk(frames -> frames
                .filter(f -> {
                    String cls = f.getClassName();
                    return !cls.startsWith("dev.rewind.rt.") || cls.endsWith("Test") || cls.contains("Test$");
                })
                .findFirst()
                .map(f -> formatFrame(f.getFileName(), f.getClassName(), f.getLineNumber()))
                .orElse(""));
    }

    public static String findUserCallerLoc() {
        return STACK_WALKER.walk(frames -> frames
                .filter(f -> {
                    String cls = f.getClassName();
                    return (!cls.startsWith("dev.rewind.rt.") || cls.endsWith("Test") || cls.contains("Test$"))
                            && !cls.startsWith("java.")
                            && !cls.startsWith("jdk.")
                            && !cls.startsWith("sun.");
                })
                .findFirst()
                .map(f -> formatFrame(f.getFileName(), f.getClassName(), f.getLineNumber()))
                .orElse(""));
    }

    /**
     * Returns {@code true} if the current thread is executing user code called from an un-shadowed
     * JDK frame ({@code java.}, {@code javax.}, {@code jdk.}, {@code sun.}), ignoring thread/reflection/executor trampolines.
     */
    public static boolean isInsideUnshadowedJdkCallback() {
        return STACK_WALKER.walk(frames -> {
            final boolean[] seenUser = {false};
            return frames.anyMatch(f -> {
                String cls = f.getClassName();
                if (cls == null || (cls.startsWith("dev.rewind.rt.") && !cls.endsWith("Test") && !cls.contains("Test$"))) {
                    return false;
                }
                if (isJdkPackage(cls)) {
                    return seenUser[0] && !isIgnoredJdkFrame(cls, f.getMethodName());
                }
                if (!cls.startsWith("dev.rewind.")) {
                    seenUser[0] = true;
                }
                return false;
            });
        });
    }

    private static boolean isJdkPackage(String cls) {
        return cls.startsWith("java.")
                || cls.startsWith("javax.")
                || cls.startsWith("jdk.")
                || cls.startsWith("sun.");
    }

    private static boolean isIgnoredJdkFrame(String cls, String method) {
        return ("java.lang.Thread".equals(cls) && "run".equals(method))
                || ("java.lang.reflect.Method".equals(cls) && "invoke".equals(method))
                || cls.startsWith("jdk.internal.reflect.")
                || cls.startsWith("sun.reflect.")
                || "java.util.concurrent.CompletableFuture".equals(cls)
                || cls.startsWith("java.util.concurrent.CompletableFuture$")
                || "java.util.concurrent.Executors".equals(cls)
                || cls.startsWith("java.util.concurrent.Executors$");
    }

    private static String formatFrame(String file, String className, int line) {
        if (file != null && !file.isEmpty()) {
            return line > 0 ? file + ":" + line : file;
        }
        return className + (line > 0 ? ":" + line : "");
    }
}
