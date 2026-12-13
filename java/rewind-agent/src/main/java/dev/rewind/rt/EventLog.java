package dev.rewind.rt;

import java.io.BufferedOutputStream;
import java.io.IOException;
import java.io.OutputStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.AtomicMoveNotSupportedException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardCopyOption;
import java.nio.file.StandardOpenOption;
import java.security.MessageDigest;
import java.security.NoSuchAlgorithmException;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashMap;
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

    public static final long DEFAULT_MAX_DEFERRED_BYTES = 4L * 1024L * 1024L;

    private static final int DEFERRED_CHUNK_SIZE = 16384;
    private static final int MAX_FIELD_CACHE_SIZE = 4096;

    private static final byte[] SEP_STEP = "{\"step\":".getBytes(StandardCharsets.US_ASCII);
    private static final byte[] SEP_T = ",\"t\":".getBytes(StandardCharsets.US_ASCII);
    private static final byte[] SEP_TID = ",\"tid\":".getBytes(StandardCharsets.US_ASCII);
    private static final byte[] SEP_LOC = ",\"loc\":".getBytes(StandardCharsets.US_ASCII);
    private static final byte[] SEP_RES = ",\"res\":".getBytes(StandardCharsets.US_ASCII);
    private static final byte[] SEP_DETAIL = ",\"detail\":".getBytes(StandardCharsets.US_ASCII);
    private static final byte[] SEP_END = "}\n".getBytes(StandardCharsets.US_ASCII);
    private static final byte[] EMPTY_JSON_STR = "\"\"".getBytes(StandardCharsets.US_ASCII);
    private static final byte[] HEX_DIGITS = "0123456789abcdef".getBytes(StandardCharsets.US_ASCII);

    private static final byte[][] KIND_BYTES;

    static {
        EventKind[] kinds = EventKind.values();
        KIND_BYTES = new byte[kinds.length][];
        for (int i = 0; i < kinds.length; i++) {
            KIND_BYTES[i] = (",\"kind\":\"" + kinds[i].name() + "\",\"op\":").getBytes(StandardCharsets.US_ASCII);
        }
    }

    private final Path path;
    private final long maxDeferredBytes;
    private OutputStream out;
    private Path spillPath = null;
    private List<byte[]> deferredChunks;
    private byte[] currentChunk;
    private int currentChunkPos = 0;
    private long deferredBytes = 0L;
    private final MessageDigest digest;
    private long eventCount = 0;
    private String cachedHash = null;
    private boolean closed = false;

    private byte[] scratch = new byte[1024];
    private int scratchPos = 0;

    private final HashMap<String, byte[]> opCache = new HashMap<>();
    private final HashMap<String, byte[]> locCache = new HashMap<>();
    private final HashMap<String, byte[]> tidCache = new HashMap<>();

    public EventLog(Path path) throws IOException {
        this(path, false, DEFAULT_MAX_DEFERRED_BYTES);
    }

    public EventLog(Path path, boolean deferFileWrite) throws IOException {
        this(path, deferFileWrite, DEFAULT_MAX_DEFERRED_BYTES);
    }

    public EventLog(Path path, boolean deferFileWrite, long maxDeferredBytes) throws IOException {
        if (maxDeferredBytes < 0L) {
            throw new IllegalArgumentException("maxDeferredBytes must be >= 0");
        }
        this.path = path;
        this.maxDeferredBytes = maxDeferredBytes;
        if (deferFileWrite) {
            this.deferredChunks = new ArrayList<>();
            this.currentChunk = new byte[DEFERRED_CHUNK_SIZE];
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

    public synchronized long getDeferredBytesInMemory() {
        return deferredBytes;
    }

    public synchronized boolean isDeferredSpilled() {
        return spillPath != null;
    }

    public synchronized void append(CanonicalEvent event) throws IOException {
        append(event.step, event.t, event.tid, event.kind, event.op, event.loc, event.res, event.detail);
    }

    public synchronized void append(
            long step,
            long t,
            String tid,
            EventKind kind,
            String op,
            String loc,
            String res,
            String detail
    ) throws IOException {
        scratchPos = 0;
        writeBytes(SEP_STEP);
        writeUnsignedLongAscii(step);
        writeBytes(SEP_T);
        writeUnsignedLongAscii(t);
        writeBytes(SEP_TID);
        writeCachedJsonString(tid, tidCache);
        writeBytes(KIND_BYTES[kind.ordinal()]);
        writeCachedJsonString(op, opCache);
        writeBytes(SEP_LOC);
        writeCachedJsonString(loc, locCache);
        writeBytes(SEP_RES);
        writeJsonQuotedUtf8(res);
        writeBytes(SEP_DETAIL);
        writeJsonQuotedUtf8(detail);
        writeBytes(SEP_END);

        int len = scratchPos;
        // Hash first: the eventHash stays complete even when the file write fails (A2:REP-08).
        digest.update(scratch, 0, len);
        eventCount++;
        cachedHash = null;
        if (out != null) {
            try {
                out.write(scratch, 0, len);
            } catch (IOException e) {
                abandonFileLocked(e);
                throw e;
            }
        } else if (deferredChunks != null) {
            if (len > maxDeferredBytes - deferredBytes) {
                spillDeferredToDiskLocked(scratch, 0, len);
            } else {
                writeDeferred(scratch, 0, len);
                deferredBytes += len;
            }
        }
    }

    // A2:REP-08 / F-SYNC-47: first I/O error writing events.jsonl. Once set the file is truncated, further
    // writes are dropped (the hash keeps going) and the run must be reported as not replayable.
    private IOException firstIoError = null;

    public synchronized IOException getFirstIoError() {
        return firstIoError;
    }

    private void spillDeferredToDiskLocked(byte[] src, int off, int len) throws IOException {
        try {
            Path parent = path.getParent();
            Path spillDir;
            if (parent != null) {
                Files.createDirectories(parent);
                spillDir = parent;
            } else {
                spillDir = path.toAbsolutePath().getParent();
            }
            String baseName = path.getFileName() != null ? path.getFileName().toString() : "events.jsonl";
            Path side = Files.createTempFile(spillDir, "." + baseName + ".", ".defer.tmp");
            spillPath = side;
            out = new BufferedOutputStream(Files.newOutputStream(side), 8192);
            if (deferredChunks != null) {
                for (byte[] chunk : deferredChunks) {
                    out.write(chunk);
                }
            }
            if (currentChunk != null && currentChunkPos > 0) {
                out.write(currentChunk, 0, currentChunkPos);
            }
            out.write(src, off, len);
            deferredChunks = null;
            currentChunk = null;
            currentChunkPos = 0;
            deferredBytes = 0L;
        } catch (IOException e) {
            abandonFileLocked(e);
            throw e;
        }
    }

    private void abandonFileLocked(IOException e) {
        if (firstIoError == null) {
            firstIoError = e;
        }
        OutputStream stream = out;
        out = null;
        deferredChunks = null;
        currentChunk = null;
        currentChunkPos = 0;
        deferredBytes = 0L;
        Path side = spillPath;
        spillPath = null;
        if (stream != null) {
            try {
                stream.close();
            } catch (IOException ignored) {
                // already failed; the first error is kept
            }
        }
        if (side != null) {
            try {
                Files.deleteIfExists(side);
            } catch (IOException ignored) {
                // already failed; best-effort spill cleanup
            }
        }
    }

    public synchronized void materializeIfDeferred() throws IOException {
        if (closed) {
            return;
        }
        if (spillPath != null) {
            try {
                if (out != null) {
                    OutputStream stream = out;
                    out = null;
                    stream.flush();
                    stream.close();
                }
                Path side = spillPath;
                try {
                    Files.move(side, path, StandardCopyOption.REPLACE_EXISTING, StandardCopyOption.ATOMIC_MOVE);
                } catch (AtomicMoveNotSupportedException e) {
                    Files.move(side, path, StandardCopyOption.REPLACE_EXISTING);
                }
                spillPath = null;
                out = new BufferedOutputStream(
                        Files.newOutputStream(path, StandardOpenOption.WRITE, StandardOpenOption.APPEND), 8192);
            } catch (IOException e) {
                abandonFileLocked(e);
                throw e;
            }
        } else if (out == null && deferredChunks != null) {
            Path parent = path.getParent();
            try {
                if (parent != null) {
                    Files.createDirectories(parent);
                }
                out = new BufferedOutputStream(Files.newOutputStream(path), 8192);
                for (byte[] chunk : deferredChunks) {
                    out.write(chunk);
                }
                if (currentChunk != null && currentChunkPos > 0) {
                    out.write(currentChunk, 0, currentChunkPos);
                }
                deferredChunks = null;
                currentChunk = null;
                currentChunkPos = 0;
                deferredBytes = 0L;
                out.flush();
            } catch (IOException e) {
                abandonFileLocked(e);
                throw e;
            }
        }
    }

    public synchronized long getEventCount() {
        return eventCount;
    }

    public synchronized void flush() throws IOException {
        if (!closed && out != null) {
            try {
                out.flush();
            } catch (IOException e) {
                abandonFileLocked(e);
                throw e;
            }
        }
    }

    public synchronized void flushIfOpen() {
        if (closed || out == null) {
            return;
        }
        try {
            out.flush();
        } catch (IOException e) {
            abandonFileLocked(e);
        }
    }

    public synchronized String getEventHash() {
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
    public synchronized void close() throws IOException {
        closed = true;
        deferredChunks = null;
        currentChunk = null;
        currentChunkPos = 0;
        deferredBytes = 0L;
        Path side = spillPath;
        spillPath = null;
        OutputStream stream = out;
        out = null;
        if (side != null) {
            try {
                if (stream != null) {
                    stream.close();
                }
            } catch (IOException e) {
                if (firstIoError == null) {
                    firstIoError = e;
                }
                throw e;
            } finally {
                try {
                    Files.deleteIfExists(side);
                } catch (IOException ignored) {
                    // best-effort spill cleanup
                }
            }
        } else if (stream != null) {
            try {
                stream.flush();
                stream.close();
            } catch (IOException e) {
                if (firstIoError == null) {
                    firstIoError = e;
                }
                throw e;
            }
        }
    }

    private void writeDeferred(byte[] src, int off, int len) {
        int remaining = len;
        int srcPos = off;
        while (remaining > 0) {
            int space = currentChunk.length - currentChunkPos;
            if (space == 0) {
                deferredChunks.add(currentChunk);
                currentChunk = new byte[DEFERRED_CHUNK_SIZE];
                currentChunkPos = 0;
                space = DEFERRED_CHUNK_SIZE;
            }
            int copy = Math.min(remaining, space);
            System.arraycopy(src, srcPos, currentChunk, currentChunkPos, copy);
            currentChunkPos += copy;
            srcPos += copy;
            remaining -= copy;
        }
    }

    private void ensureScratch(int additional) {
        int required = scratchPos + additional;
        if (required > scratch.length) {
            int newCap = scratch.length << 1;
            if (newCap < required) {
                newCap = required;
            }
            scratch = Arrays.copyOf(scratch, newCap);
        }
    }

    private void writeBytes(byte[] bytes) {
        ensureScratch(bytes.length);
        System.arraycopy(bytes, 0, scratch, scratchPos, bytes.length);
        scratchPos += bytes.length;
    }

    private void writeCachedJsonString(String s, HashMap<String, byte[]> cache) {
        if (s == null || s.isEmpty()) {
            writeBytes(EMPTY_JSON_STR);
            return;
        }
        byte[] cached = cache.get(s);
        if (cached != null) {
            writeBytes(cached);
            return;
        }
        int start = scratchPos;
        writeJsonQuotedUtf8(s);
        int len = scratchPos - start;
        byte[] encoded = new byte[len];
        System.arraycopy(scratch, start, encoded, 0, len);
        if (cache.size() >= MAX_FIELD_CACHE_SIZE) {
            cache.clear();
        }
        cache.put(s, encoded);
    }

    private void writeUnsignedLongAscii(long v) {
        if (v == 0L) {
            ensureScratch(1);
            scratch[scratchPos++] = '0';
            return;
        }
        ensureScratch(20);
        int start = scratchPos;
        if (v < 0L) {
            long h = v >>> 1;
            long q = h / 5L;
            int rem = (int) (v - q * 10L);
            scratch[scratchPos++] = (byte) ('0' + rem);
            v = q;
        }
        while (v > 0L) {
            long q = v / 10L;
            int rem = (int) (v - q * 10L);
            scratch[scratchPos++] = (byte) ('0' + rem);
            v = q;
        }
        int lo = start;
        int hi = scratchPos - 1;
        while (lo < hi) {
            byte tmp = scratch[lo];
            scratch[lo] = scratch[hi];
            scratch[hi] = tmp;
            lo++;
            hi--;
        }
    }

    private void writeJsonQuotedUtf8(String s) {
        if (s == null || s.isEmpty()) {
            writeBytes(EMPTY_JSON_STR);
            return;
        }
        int len = s.length();
        ensureScratch(len + 2);
        scratch[scratchPos++] = '"';
        for (int i = 0; i < len; i++) {
            char c = s.charAt(i);
            if (c >= 0x20 && c < 0x80) {
                if (c == '"' || c == '\\') {
                    ensureScratch(len - i + 2);
                    scratch[scratchPos++] = '\\';
                    scratch[scratchPos++] = (byte) c;
                } else {
                    scratch[scratchPos++] = (byte) c;
                }
            } else if (c < 0x20) {
                switch (c) {
                    case '\b':
                        ensureScratch(len - i + 2);
                        scratch[scratchPos++] = '\\';
                        scratch[scratchPos++] = 'b';
                        break;
                    case '\f':
                        ensureScratch(len - i + 2);
                        scratch[scratchPos++] = '\\';
                        scratch[scratchPos++] = 'f';
                        break;
                    case '\n':
                        ensureScratch(len - i + 2);
                        scratch[scratchPos++] = '\\';
                        scratch[scratchPos++] = 'n';
                        break;
                    case '\r':
                        ensureScratch(len - i + 2);
                        scratch[scratchPos++] = '\\';
                        scratch[scratchPos++] = 'r';
                        break;
                    case '\t':
                        ensureScratch(len - i + 2);
                        scratch[scratchPos++] = '\\';
                        scratch[scratchPos++] = 't';
                        break;
                    default:
                        ensureScratch(len - i + 6);
                        scratch[scratchPos++] = '\\';
                        scratch[scratchPos++] = 'u';
                        scratch[scratchPos++] = '0';
                        scratch[scratchPos++] = '0';
                        scratch[scratchPos++] = HEX_DIGITS[(c >>> 4) & 0x0F];
                        scratch[scratchPos++] = HEX_DIGITS[c & 0x0F];
                        break;
                }
            } else if (c < 0x800) {
                ensureScratch(len - i + 2);
                scratch[scratchPos++] = (byte) (0xC0 | (c >>> 6));
                scratch[scratchPos++] = (byte) (0x80 | (c & 0x3F));
            } else if (Character.isSurrogate(c)) {
                if (Character.isHighSurrogate(c) && i + 1 < len && Character.isLowSurrogate(s.charAt(i + 1))) {
                    int cp = Character.toCodePoint(c, s.charAt(++i));
                    ensureScratch(len - i + 4);
                    scratch[scratchPos++] = (byte) (0xF0 | (cp >>> 18));
                    scratch[scratchPos++] = (byte) (0x80 | ((cp >>> 12) & 0x3F));
                    scratch[scratchPos++] = (byte) (0x80 | ((cp >>> 6) & 0x3F));
                    scratch[scratchPos++] = (byte) (0x80 | (cp & 0x3F));
                } else {
                    ensureScratch(len - i + 3);
                    scratch[scratchPos++] = (byte) 0xEF;
                    scratch[scratchPos++] = (byte) 0xBF;
                    scratch[scratchPos++] = (byte) 0xBD;
                }
            } else {
                ensureScratch(len - i + 3);
                scratch[scratchPos++] = (byte) (0xE0 | (c >>> 12));
                scratch[scratchPos++] = (byte) (0x80 | ((c >>> 6) & 0x3F));
                scratch[scratchPos++] = (byte) (0x80 | (c & 0x3F));
            }
        }
        scratch[scratchPos++] = '"';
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
