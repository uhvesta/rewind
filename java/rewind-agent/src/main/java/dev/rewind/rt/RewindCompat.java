package dev.rewind.rt;

import java.io.IOException;
import java.io.OutputStream;
import java.lang.invoke.MethodHandle;
import java.lang.invoke.MethodHandles;
import java.lang.invoke.MethodType;
import java.nio.ByteBuffer;
import java.nio.CharBuffer;
import java.nio.channels.SelectionKey;
import java.nio.channels.Selector;
import java.nio.charset.Charset;
import java.nio.charset.CharsetDecoder;
import java.nio.charset.CharsetEncoder;
import java.nio.charset.CodingErrorAction;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.OpenOption;
import java.nio.file.Path;
import java.util.Iterator;
import java.util.Objects;
import java.util.function.Consumer;

/**
 * Java 8 compatible helpers for standard-library conveniences introduced in Java 9/11.
 */
public final class RewindCompat {

    private static final MethodHandle SELECTOR_SELECT_ACTION = findSelectorMethod(
            "select", MethodType.methodType(int.class, Consumer.class));
    private static final MethodHandle SELECTOR_SELECT_TIMEOUT_ACTION = findSelectorMethod(
            "select", MethodType.methodType(int.class, Consumer.class, long.class));
    private static final MethodHandle SELECTOR_SELECT_NOW_ACTION = findSelectorMethod(
            "selectNow", MethodType.methodType(int.class, Consumer.class));

    private RewindCompat() {
    }

    public static boolean isBlank(String s) {
        if (s == null || s.isEmpty()) {
            return true;
        }
        int len = s.length();
        for (int i = 0; i < len; ) {
            int cp = s.codePointAt(i);
            if (!Character.isWhitespace(cp)) {
                return false;
            }
            i += Character.charCount(cp);
        }
        return true;
    }

    public static String readUtf8(Path path) throws IOException {
        return readString(path, StandardCharsets.UTF_8);
    }

    public static void writeUtf8(Path path, String content) throws IOException {
        writeString(path, content, StandardCharsets.UTF_8);
    }

    public static String readString(Path path, Charset cs) throws IOException {
        Objects.requireNonNull(path, "path");
        Objects.requireNonNull(cs, "cs");
        byte[] bytes = Files.readAllBytes(path);
        CharsetDecoder decoder = cs.newDecoder()
                .onMalformedInput(CodingErrorAction.REPORT)
                .onUnmappableCharacter(CodingErrorAction.REPORT);
        return decoder.decode(ByteBuffer.wrap(bytes)).toString();
    }

    public static Path writeString(Path path, CharSequence csq, Charset cs, OpenOption... options)
            throws IOException {
        Objects.requireNonNull(path, "path");
        Objects.requireNonNull(csq, "csq");
        Objects.requireNonNull(cs, "cs");
        CharsetEncoder encoder = cs.newEncoder()
                .onMalformedInput(CodingErrorAction.REPORT)
                .onUnmappableCharacter(CodingErrorAction.REPORT);
        ByteBuffer encoded = encoder.encode(CharBuffer.wrap(csq));
        byte[] bytes = new byte[encoded.remaining()];
        encoded.get(bytes);
        try (OutputStream out = Files.newOutputStream(path, options)) {
            out.write(bytes);
        }
        return path;
    }

    public static int javaFeatureVersion() {
        String raw = System.getProperty("java.specification.version");
        if (isBlank(raw)) {
            raw = System.getProperty("java.version", "1.8");
        }
        String v = raw.trim();
        if (v.startsWith("1.")) {
            v = v.substring(2);
        }
        int end = 0;
        while (end < v.length() && Character.isDigit(v.charAt(end))) {
            end++;
        }
        if (end == 0) {
            return 8;
        }
        try {
            int parsed = Integer.parseInt(v.substring(0, end));
            return parsed > 0 ? parsed : 8;
        } catch (NumberFormatException ignored) {
            return 8;
        }
    }

    public static int selectorSelect(Selector sel, Consumer<SelectionKey> action) throws IOException {
        if (SELECTOR_SELECT_ACTION != null) {
            try {
                return (int) SELECTOR_SELECT_ACTION.invokeExact(sel, action);
            } catch (Throwable t) {
                throw rethrowIo(t);
            }
        }
        Objects.requireNonNull(action, "action");
        int ready = sel.select();
        dispatchSelectedKeys(sel, action);
        return ready;
    }

    public static int selectorSelect(Selector sel, Consumer<SelectionKey> action, long timeoutMs)
            throws IOException {
        if (SELECTOR_SELECT_TIMEOUT_ACTION != null) {
            try {
                return (int) SELECTOR_SELECT_TIMEOUT_ACTION.invokeExact(sel, action, timeoutMs);
            } catch (Throwable t) {
                throw rethrowIo(t);
            }
        }
        Objects.requireNonNull(action, "action");
        int ready = sel.select(timeoutMs);
        dispatchSelectedKeys(sel, action);
        return ready;
    }

    public static int selectorSelectNow(Selector sel, Consumer<SelectionKey> action) throws IOException {
        if (SELECTOR_SELECT_NOW_ACTION != null) {
            try {
                return (int) SELECTOR_SELECT_NOW_ACTION.invokeExact(sel, action);
            } catch (Throwable t) {
                throw rethrowIo(t);
            }
        }
        Objects.requireNonNull(action, "action");
        int ready = sel.selectNow();
        dispatchSelectedKeys(sel, action);
        return ready;
    }

    private static MethodHandle findSelectorMethod(String name, MethodType type) {
        try {
            return MethodHandles.publicLookup().findVirtual(Selector.class, name, type);
        } catch (NoSuchMethodException | IllegalAccessException ignored) {
            return null;
        }
    }

    private static void dispatchSelectedKeys(Selector sel, Consumer<SelectionKey> action) {
        Iterator<SelectionKey> it = sel.selectedKeys().iterator();
        while (it.hasNext()) {
            SelectionKey key = it.next();
            it.remove();
            action.accept(key);
        }
    }

    public static Class<?> loadReflectiveClass(String name, ClassLoader preferred) throws ClassNotFoundException {
        if (preferred != null) {
            try {
                return Class.forName(name, false, preferred);
            } catch (ClassNotFoundException ignored) {
            }
        }
        ClassLoader tccl = Thread.currentThread().getContextClassLoader();
        if (tccl != null && tccl != preferred) {
            try {
                return Class.forName(name, false, tccl);
            } catch (ClassNotFoundException ignored) {
            }
        }
        ClassLoader sys = ClassLoader.getSystemClassLoader();
        if (sys != null && sys != preferred && sys != tccl) {
            try {
                return Class.forName(name, false, sys);
            } catch (ClassNotFoundException ignored) {
            }
        }
        return Class.forName(name);
    }

    private static IOException rethrowIo(Throwable t) throws IOException {
        if (t instanceof IOException) {
            throw (IOException) t;
        }
        if (t instanceof RuntimeException) {
            throw (RuntimeException) t;
        }
        if (t instanceof Error) {
            throw (Error) t;
        }
        throw new IOException(t);
    }
}
