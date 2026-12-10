package dev.rewind.rt;

/**
 * Java 9+ MRJAR stack-frame caller lookup backed by {@link StackWalker}.
 */
public final class RewindStackWalker {

    private static final StackWalker STACK_WALKER = StackWalker.getInstance();

    private RewindStackWalker() {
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

    private static String formatFrame(String file, String className, int line) {
        if (file != null && !file.isEmpty()) {
            return line > 0 ? file + ":" + line : file;
        }
        return className + (line > 0 ? ":" + line : "");
    }
}
