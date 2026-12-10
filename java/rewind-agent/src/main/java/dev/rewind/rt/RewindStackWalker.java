package dev.rewind.rt;

/**
 * Java 8 fallback stack-frame caller lookup; overridden by {@code StackWalker} in Java 9+.
 */
public final class RewindStackWalker {

    private RewindStackWalker() {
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

    private static String formatFrame(String file, String className, int line) {
        if (file != null && !file.isEmpty()) {
            return line > 0 ? file + ":" + line : file;
        }
        return className + (line > 0 ? ":" + line : "");
    }
}
