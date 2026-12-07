package dev.rewind.rt;

import java.io.BufferedOutputStream;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.OutputStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.security.MessageDigest;
import java.security.NoSuchAlgorithmException;
import java.util.ArrayList;
import java.util.List;

/**
 * Canonical events.jsonl serializer/parser + SHA-256 eventHash calculator matching section 2.5.
 * Zero external dependencies (java.base only).
 */
public final class EventLog implements AutoCloseable {

    public enum EventKind {
        RUN_START,
        THREAD_CREATE,
        THREAD_START,
        THREAD_END,
        STEP,
        SYNC_TRY,
        SYNC_ACQUIRE,
        SYNC_BLOCK,
        SYNC_RELEASE,
        SLEEP,
        CLOCK_JUMP,
        RANDOM,
        MEM_READ,
        MEM_WRITE,
        EXTERNAL_IO,
        UNMANAGED,
        DEADLOCK,
        TIMEOUT,
        RUN_END
    }

    public static final class CanonicalEvent {
        public final long step;
        public final long t;
        public final String tid;
        public final EventKind kind;
        public final String op;
        public final String loc;
        public final String res;
        public final String detail;

        public CanonicalEvent(
                long step,
                long t,
                String tid,
                EventKind kind,
                String op,
                String loc,
                String res,
                String detail
        ) {
            this.step = step;
            this.t = t;
            this.tid = tid == null ? "" : tid;
            this.kind = kind;
            this.op = op == null ? "" : op;
            this.loc = loc == null ? "" : loc;
            this.res = res == null ? "" : res;
            this.detail = detail == null ? "" : detail;
        }

        public String toCanonicalLine() {
            StringBuilder sb = new StringBuilder(128);
            sb.append("{\"step\":").append(Long.toUnsignedString(step));
            sb.append(",\"t\":").append(Long.toUnsignedString(t));
            sb.append(",\"tid\":");
            appendJsonString(sb, tid);
            sb.append(",\"kind\":\"");
            sb.append(kind.name());
            sb.append("\",\"op\":");
            appendJsonString(sb, op);
            sb.append(",\"loc\":");
            appendJsonString(sb, loc);
            sb.append(",\"res\":");
            appendJsonString(sb, res);
            sb.append(",\"detail\":");
            appendJsonString(sb, detail);
            sb.append("}\n");
            return sb.toString();
        }
    }

    private final Path path;
    private OutputStream out;
    private ByteArrayOutputStream deferredBuf;
    private final MessageDigest digest;
    private long eventCount = 0;
    private String cachedHash = null;

    public EventLog(Path path) throws IOException {
        this(path, false);
    }

    public EventLog(Path path, boolean deferFileWrite) throws IOException {
        this.path = path;
        if (deferFileWrite) {
            this.deferredBuf = new ByteArrayOutputStream(4096);
        } else {
            Path parent = path.getParent();
            if (parent != null) {
                Files.createDirectories(parent);
            }
            this.out = new BufferedOutputStream(Files.newOutputStream(path), 8192);
        }
        try {
            this.digest = MessageDigest.getInstance("SHA-256");
        } catch (NoSuchAlgorithmException e) {
            throw new IOException("SHA-256 unavailable", e);
        }
    }

    public void append(CanonicalEvent event) throws IOException {
        byte[] bytes = event.toCanonicalLine().getBytes(StandardCharsets.UTF_8);
        if (out != null) {
            out.write(bytes);
        } else if (deferredBuf != null) {
            deferredBuf.write(bytes);
        }
        digest.update(bytes);
        eventCount++;
        cachedHash = null;
    }

    public void materializeIfDeferred() throws IOException {
        if (out == null && deferredBuf != null) {
            Path parent = path.getParent();
            if (parent != null) {
                Files.createDirectories(parent);
            }
            out = new BufferedOutputStream(Files.newOutputStream(path), 8192);
            deferredBuf.writeTo(out);
            deferredBuf = null;
            out.flush();
        }
    }

    public long getEventCount() {
        return eventCount;
    }

    public void flush() throws IOException {
        if (out != null) {
            out.flush();
        }
    }

    public String getEventHash() {
        if (cachedHash == null) {
            try {
                MessageDigest clone = (MessageDigest) digest.clone();
                cachedHash = "sha256:" + toLowerHex(clone.digest());
            } catch (CloneNotSupportedException e) {
                cachedHash = "sha256:" + toLowerHex(digest.digest());
            }
        }
        return cachedHash;
    }

    @Override
    public void close() throws IOException {
        deferredBuf = null;
        if (out != null) {
            out.flush();
            out.close();
            out = null;
        }
    }

    public static List<CanonicalEvent> readAll(Path path) throws IOException {
        List<String> lines = Files.readAllLines(path, StandardCharsets.UTF_8);
        List<CanonicalEvent> events = new ArrayList<>(lines.size());
        for (String line : lines) {
            if (!line.isEmpty()) {
                events.add(parseLine(line));
            }
        }
        return events;
    }

    public static CanonicalEvent parseLine(String line) throws IOException {
        int pos = 0;
        int len = line.length();
        pos = skipWs(line, pos);
        if (pos >= len || line.charAt(pos) != '{') {
            throw new IOException("Expected '{' in event JSON: " + line);
        }
        pos++;

        long step = 0;
        long t = 0;
        String tid = "";
        EventKind kind = EventKind.STEP;
        String op = "";
        String loc = "";
        String res = "";
        String detail = "";

        while (pos < len) {
            pos = skipWs(line, pos);
            if (pos < len && line.charAt(pos) == '}') {
                break;
            }
            String[] keyOut = new String[1];
            pos = parseJsonString(line, pos, keyOut);
            String key = keyOut[0];
            pos = skipWs(line, pos);
            if (pos >= len || line.charAt(pos) != ':') {
                throw new IOException("Expected ':' after key " + key);
            }
            pos = skipWs(line, pos + 1);
            if ("step".equals(key) || "t".equals(key)) {
                int start = pos;
                while (pos < len && Character.isDigit(line.charAt(pos))) {
                    pos++;
                }
                long val = Long.parseUnsignedLong(line.substring(start, pos));
                if ("step".equals(key)) {
                    step = val;
                } else {
                    t = val;
                }
            } else {
                String[] valOut = new String[1];
                pos = parseJsonString(line, pos, valOut);
                switch (key) {
                    case "tid":
                        tid = valOut[0];
                        break;
                    case "kind":
                        kind = EventKind.valueOf(valOut[0]);
                        break;
                    case "op":
                        op = valOut[0];
                        break;
                    case "loc":
                        loc = valOut[0];
                        break;
                    case "res":
                        res = valOut[0];
                        break;
                    case "detail":
                        detail = valOut[0];
                        break;
                    default:
                        break;
                }
            }
            pos = skipWs(line, pos);
            if (pos < len && line.charAt(pos) == ',') {
                pos++;
            }
        }
        return new CanonicalEvent(step, t, tid, kind, op, loc, res, detail);
    }

    private static int skipWs(String s, int pos) {
        while (pos < s.length() && Character.isWhitespace(s.charAt(pos))) {
            pos++;
        }
        return pos;
    }

    private static int parseJsonString(String s, int pos, String[] out) throws IOException {
        if (pos >= s.length() || s.charAt(pos) != '"') {
            throw new IOException("Expected '\"' at pos " + pos);
        }
        pos++;
        StringBuilder sb = new StringBuilder();
        while (pos < s.length()) {
            char c = s.charAt(pos++);
            if (c == '"') {
                out[0] = sb.toString();
                return pos;
            }
            if (c == '\\') {
                if (pos >= s.length()) {
                    throw new IOException("Unterminated escape in JSON string");
                }
                char esc = s.charAt(pos++);
                switch (esc) {
                    case '"': sb.append('"'); break;
                    case '\\': sb.append('\\'); break;
                    case '/': sb.append('/'); break;
                    case 'b': sb.append('\b'); break;
                    case 'f': sb.append('\f'); break;
                    case 'n': sb.append('\n'); break;
                    case 'r': sb.append('\r'); break;
                    case 't': sb.append('\t'); break;
                    case 'u':
                        if (pos + 4 > s.length()) {
                            throw new IOException("Invalid \\u escape");
                        }
                        int code = Integer.parseInt(s.substring(pos, pos + 4), 16);
                        sb.append((char) code);
                        pos += 4;
                        break;
                    default:
                        throw new IOException("Unknown escape \\" + esc);
                }
            } else {
                sb.append(c);
            }
        }
        throw new IOException("Unterminated JSON string");
    }

    public static void appendJsonString(StringBuilder sb, String s) {
        sb.append('"');
        if (s != null) {
            for (int i = 0; i < s.length(); i++) {
                char c = s.charAt(i);
                switch (c) {
                    case '"': sb.append("\\\""); break;
                    case '\\': sb.append("\\\\"); break;
                    case '\b': sb.append("\\b"); break;
                    case '\f': sb.append("\\f"); break;
                    case '\n': sb.append("\\n"); break;
                    case '\r': sb.append("\\r"); break;
                    case '\t': sb.append("\\t"); break;
                    default:
                        if (c < 0x20) {
                            sb.append(String.format("\\u%04x", (int) c));
                        } else {
                            sb.append(c);
                        }
                        break;
                }
            }
        }
        sb.append('"');
    }

    public static String toLowerHex(byte[] bytes) {
        char[] hex = new char[bytes.length * 2];
        final char[] digits = "0123456789abcdef".toCharArray();
        for (int i = 0; i < bytes.length; i++) {
            int b = bytes[i] & 0xFF;
            hex[i * 2] = digits[b >>> 4];
            hex[i * 2 + 1] = digits[b & 0x0F];
        }
        return new String(hex);
    }
}
