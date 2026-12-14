package dev.rewind.rt;

/**
 * Java 8 fallback stack-frame caller lookup; overridden by {@code StackWalker} in Java 9+.
 */
public final class RewindStackWalker {

    private static final class ClassContextAccessor extends SecurityManager {
        Class<?>[] stack() {
            return getClassContext();
        }
    }

    private static final ClassContextAccessor CLASS_CONTEXT = createClassContextAccessor();

    private static ClassContextAccessor createClassContextAccessor() {
        try {
            return new ClassContextAccessor();
        } catch (Throwable t) {
            return null;
        }
    }

    private RewindStackWalker() {
    }

    public static Class<?> findUserCallerClass() {
        if (CLASS_CONTEXT == null) {
            return null;
        }
        try {
            for (Class<?> c : CLASS_CONTEXT.stack()) {
                String cls = c.getName();
                if (!cls.startsWith("dev.rewind.rt.") || cls.endsWith("Test") || cls.contains("Test$")) {
                    return c;
                }
            }
        } catch (Throwable ignored) {
        }
        return null;
    }

    public static String findLockCallerLoc() {
        for (StackTraceElement f : new Throwable().getStackTrace()) {
            String cls = f.getClassName();
            if (!cls.startsWith("dev.rewind.rt.") || cls.endsWith("Test") || cls.contains("Test$")) {
                return formatFrame(f.getFileName(), cls, f.getLineNumber());
            }
        }
        return "";
    }

    public static String findUserCallerLoc() {
        for (StackTraceElement f : new Throwable().getStackTrace()) {
            String cls = f.getClassName();
            if ((!cls.startsWith("dev.rewind.rt.") || cls.endsWith("Test") || cls.contains("Test$"))
                    && !cls.startsWith("java.")
                    && !cls.startsWith("jdk.")
                    && !cls.startsWith("sun.")) {
                return formatFrame(f.getFileName(), cls, f.getLineNumber());
            }
        }
        return "";
    }

    /**
     * Returns {@code true} if the current thread is executing user code called from an un-shadowed
     * JDK frame ({@code java.}, {@code javax.}, {@code jdk.}, {@code sun.}), ignoring thread/reflection/executor trampolines.
     */
    public static boolean isInsideUnshadowedJdkCallback() {
        boolean seenUser = false;
        for (StackTraceElement f : new Throwable().getStackTrace()) {
            String cls = f.getClassName();
            if (cls == null || (cls.startsWith("dev.rewind.rt.") && !cls.endsWith("Test") && !cls.contains("Test$"))) {
                continue;
            }
            if (isJdkPackage(cls)) {
                if (seenUser && !isIgnoredJdkFrame(cls, f.getMethodName())) {
                    return true;
                }
            } else if (!cls.startsWith("dev.rewind.")) {
                seenUser = true;
            }
        }
        return false;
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
