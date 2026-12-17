package dev.rewind.rt;

import java.io.BufferedInputStream;
import java.io.BufferedOutputStream;
import java.io.EOFException;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;

/**
 * Binary LEB128 varint schedule.bin reader/writer matching section 2.4 of the spec.
 * Zero external dependencies (java.base only).
 */
public final class ScheduleCodec {
    public static final byte[] MAGIC = {'R', 'W', 'N', 'D'};
    public static final int VERSION = 1;
    public static final int FLAGS = 0;

    public static final byte KIND_YIELD = 0;
    public static final byte KIND_CLOCK_JUMP = 1;
    public static final byte KIND_UNBLOCK = 2;
    public static final byte KIND_THREAD_EXIT = 3;

    private ScheduleCodec() {}

    public static final class StepRecord {
        public final int threadId;
        public final byte decisionKind;
        public final long clockAdvanceNs;

        public StepRecord(int threadId, byte decisionKind, long clockAdvanceNs) {
            this.threadId = threadId;
            this.decisionKind = decisionKind;
            this.clockAdvanceNs = clockAdvanceNs;
        }
    }

    public static final class ScheduleData {
        public final long seed;
        public final List<StepRecord> records;

        public ScheduleData(long seed, List<StepRecord> records) {
            this.seed = seed;
            this.records = records;
        }
    }

    public static final class Writer implements AutoCloseable {
        private final OutputStream out;

        public Writer(Path path, long seed) throws IOException {
            Path parent = path.getParent();
            if (parent != null) {
                Files.createDirectories(parent);
            }
            this.out = new BufferedOutputStream(Files.newOutputStream(path), 8192);
            writeHeader(out, seed);
        }

        public void writeRecord(int threadId, byte decisionKind, long clockAdvanceNs) throws IOException {
            writeVarU32(out, threadId);
            out.write(decisionKind & 0xFF);
            if (decisionKind == KIND_CLOCK_JUMP) {
                writeVarU64(out, clockAdvanceNs);
            }
        }

        public void flush() throws IOException {
            out.flush();
        }

        @Override
        public void close() throws IOException {
            out.flush();
            out.close();
        }
    }

    public static ScheduleData read(Path path) throws IOException {
        try (InputStream in = new BufferedInputStream(Files.newInputStream(path), 8192)) {
            byte[] magic = readExact(in, 4);
            if (!Arrays.equals(magic, MAGIC)) {
                throw new IOException("Invalid schedule.bin magic header");
            }
            int version = readU16LE(in);
            if (version != VERSION) {
                throw new IOException("Unsupported schedule.bin version: " + version);
            }
            readU16LE(in); // flags
            long seed = readU64LE(in);

            List<StepRecord> records = new ArrayList<>();
            while (true) {
                int first = in.read();
                if (first == -1) {
                    break;
                }
                int threadId = readVarU32WithFirst(in, first);
                int kindByte = in.read();
                if (kindByte == -1) {
                    throw new EOFException("Truncated decision_kind in schedule.bin");
                }
                byte decisionKind = (byte) kindByte;
                long clockAdvanceNs = 0L;
                if (decisionKind == KIND_CLOCK_JUMP) {
                    clockAdvanceNs = readVarU64(in);
                }
                records.add(new StepRecord(threadId, decisionKind, clockAdvanceNs));
            }
            return new ScheduleData(seed, records);
        }
    }

    private static void writeHeader(OutputStream out, long seed) throws IOException {
        out.write(MAGIC);
        writeU16LE(out, VERSION);
        writeU16LE(out, FLAGS);
        writeU64LE(out, seed);
    }

    private static void writeU16LE(OutputStream out, int v) throws IOException {
        out.write(v & 0xFF);
        out.write((v >>> 8) & 0xFF);
    }

    private static void writeU64LE(OutputStream out, long v) throws IOException {
        for (int i = 0; i < 8; i++) {
            out.write((int) ((v >>> (i * 8)) & 0xFF));
        }
    }

    private static void writeVarU32(OutputStream out, int v) throws IOException {
        long u = Integer.toUnsignedLong(v);
        while (u >= 0x80L) {
            out.write((int) ((u & 0x7FL) | 0x80L));
            u >>>= 7;
        }
        out.write((int) u);
    }

    private static void writeVarU64(OutputStream out, long v) throws IOException {
        long u = v;
        while ((u & ~0x7FL) != 0L) {
            out.write((int) ((u & 0x7FL) | 0x80L));
            u >>>= 7;
        }
        out.write((int) u);
    }

    private static byte[] readExact(InputStream in, int len) throws IOException {
        byte[] buf = new byte[len];
        int off = 0;
        while (off < len) {
            int n = in.read(buf, off, len - off);
            if (n < 0) {
                throw new EOFException("Unexpected EOF in schedule.bin");
            }
            off += n;
        }
        return buf;
    }

    private static int readU16LE(InputStream in) throws IOException {
        byte[] b = readExact(in, 2);
        return (b[0] & 0xFF) | ((b[1] & 0xFF) << 8);
    }

    private static long readU64LE(InputStream in) throws IOException {
        byte[] b = readExact(in, 8);
        long v = 0L;
        for (int i = 0; i < 8; i++) {
            v |= (b[i] & 0xFFL) << (i * 8);
        }
        return v;
    }

    private static int readVarU32WithFirst(InputStream in, int firstByte) throws IOException {
        long result = firstByte & 0x7FL;
        int shift = 7;
        int b = firstByte;
        while ((b & 0x80) != 0) {
            b = in.read();
            if (b == -1) {
                throw new EOFException("Truncated LEB128 u32 in schedule.bin");
            }
            if (shift > 28 || (shift == 28 && b > 0x0F)) {
                throw new IOException("LEB128 u32 overflow");
            }
            result |= (long) (b & 0x7F) << shift;
            shift += 7;
        }
        return (int) result;
    }

    private static long readVarU64(InputStream in) throws IOException {
        long result = 0L;
        int shift = 0;
        while (true) {
            int b = in.read();
            if (b == -1) {
                throw new EOFException("Truncated LEB128 u64 in schedule.bin");
            }
            if (shift > 63 || (shift == 63 && b > 0x01)) {
                throw new IOException("LEB128 u64 overflow");
            }
            result |= (long) (b & 0x7F) << shift;
            if ((b & 0x80) == 0) {
                return result;
            }
            shift += 7;
        }
    }
}
