package dev.rewind.rt;

import java.io.IOException;
import java.io.InterruptedIOException;
import java.io.PipedInputStream;
import java.io.PipedOutputStream;
import java.util.concurrent.locks.Condition;

/**
 * Cooperative PipedInputStream subclass backed by RewindReentrantLock and Conditions so
 * cross-thread pipe reads/writes and blocking backpressure run deterministically under
 * RewindScheduler. Falls back to super when paired with a non-Rewind PipedOutputStream.
 */
public class RewindPipedInputStream extends PipedInputStream {

    // A2:JMM-11: no HB through the bookkeeping lock. Writes (and the writer's close) accumulate into
    // writtenHb; a read that returns >= 1 byte or EOF acquires it. available()/blocking-writer: no edge.
    final RewindReentrantLock lock = new RewindReentrantLock(false, true, false);
    private long[] writtenHb;
    final Condition notEmpty = lock.newCondition();
    final Condition notFull = lock.newCondition();

    private final byte[] coopBuf;
    private int head = 0;
    private int tail = 0;
    private int count = 0;

    boolean coopConnected = false;
    boolean fallbackConnected = false;
    boolean coopClosedByReader = false;
    boolean coopClosedByWriter = false;

    public RewindPipedInputStream() {
        super();
        this.coopBuf = new byte[PIPE_SIZE];
    }

    public RewindPipedInputStream(int pipeSize) {
        super(pipeSize);
        this.coopBuf = new byte[pipeSize];
    }

    public RewindPipedInputStream(PipedOutputStream src) throws IOException {
        this();
        connect(src);
    }

    public RewindPipedInputStream(PipedOutputStream src, int pipeSize) throws IOException {
        this(pipeSize);
        connect(src);
    }

    void unlockIfHeld() {
        if (lock.isHeldByCurrentThread()) {
            lock.unlock();
        }
    }

    void acceptCoopConnection() throws IOException {
        lock.lock();
        try {
            if (coopConnected || fallbackConnected) {
                throw new IOException("Already connected");
            }
            coopConnected = true;
            coopClosedByReader = false;
            coopClosedByWriter = false;
            head = 0;
            tail = 0;
            count = 0;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public void connect(PipedOutputStream src) throws IOException {
        if (src == null) {
            throw new NullPointerException();
        }
        lock.lock();
        try {
            if (coopConnected || fallbackConnected) {
                throw new IOException("Already connected");
            }
            if (!(src instanceof RewindPipedOutputStream)) {
                fallbackConnected = true;
            }
        } finally {
            unlockIfHeld();
        }
        if (src instanceof RewindPipedOutputStream) {
            src.connect(this);
        } else {
            super.connect(src);
        }
    }

    @Override
    protected void receive(int b) throws IOException {
        boolean isCoop;
        lock.lock();
        try {
            isCoop = coopConnected;
            if (isCoop) {
                writeByteLocked(b);
                return;
            }
        } finally {
            unlockIfHeld();
        }
        super.receive(b);
    }

    void coopWriteByte(int b) throws IOException {
        lock.lock();
        try {
            if (!coopConnected) {
                throw new IOException("Pipe not connected");
            }
            writeByteLocked(b);
        } finally {
            unlockIfHeld();
        }
    }

    private void writeByteLocked(int b) throws IOException {
        if (coopClosedByReader || coopClosedByWriter) {
            throw new IOException("Pipe closed");
        }
        while (count == coopBuf.length) {
            if (coopClosedByReader || coopClosedByWriter) {
                throw new IOException("Pipe closed");
            }
            try {
                notFull.await();
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
                throw new InterruptedIOException();
            }
        }
        if (coopClosedByReader || coopClosedByWriter) {
            throw new IOException("Pipe closed");
        }
        coopBuf[tail] = (byte) b;
        tail = (tail + 1) % coopBuf.length;
        count++;
        published();
        notEmpty.signalAll();
    }

    void coopWriteBytes(byte[] b, int off, int len) throws IOException {
        int remaining = len;
        int pos = off;
        int written = 0;
        lock.lock();
        try {
            if (!coopConnected) {
                throw new IOException("Pipe not connected");
            }
            while (remaining > 0) {
                if (coopClosedByReader || coopClosedByWriter) {
                    throw new IOException("Pipe closed");
                }
                while (count == coopBuf.length) {
                    if (coopClosedByReader || coopClosedByWriter) {
                        throw new IOException("Pipe closed");
                    }
                    try {
                        notFull.await();
                    } catch (InterruptedException e) {
                        Thread.currentThread().interrupt();
                        InterruptedIOException ioe = new InterruptedIOException();
                        ioe.bytesTransferred = written;
                        throw ioe;
                    }
                }
                if (coopClosedByReader || coopClosedByWriter) {
                    throw new IOException("Pipe closed");
                }
                int avail = coopBuf.length - count;
                int chunk = Math.min(remaining, avail);
                int firstPart = Math.min(chunk, coopBuf.length - tail);
                System.arraycopy(b, pos, coopBuf, tail, firstPart);
                int secondPart = chunk - firstPart;
                if (secondPart > 0) {
                    System.arraycopy(b, pos + firstPart, coopBuf, 0, secondPart);
                }
                tail = (tail + chunk) % coopBuf.length;
                count += chunk;
                pos += chunk;
                remaining -= chunk;
                written += chunk;
                published();
                notEmpty.signalAll();
            }
        } finally {
            unlockIfHeld();
        }
    }

    private void published() {
        writtenHb = RewindScheduler.mergeClockArrays(writtenHb, RewindScheduler.snapshotAndBumpHbClock());
    }

    void coopFlush() {
        lock.lock();
        try {
            notEmpty.signalAll();
        } finally {
            unlockIfHeld();
        }
    }

    void coopCloseWriter() {
        lock.lock();
        try {
            coopClosedByWriter = true;
            published();
            notEmpty.signalAll();
            notFull.signalAll();
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public int read() throws IOException {
        boolean isCoop;
        lock.lock();
        try {
            isCoop = coopConnected;
            if (isCoop) {
                if (coopClosedByReader) {
                    throw new IOException("Pipe closed");
                }
                while (count == 0) {
                    if (coopClosedByWriter) {
                        RewindScheduler.mergeHbClock(writtenHb);
                        return -1;
                    }
                    try {
                        notEmpty.await();
                    } catch (InterruptedException e) {
                        Thread.currentThread().interrupt();
                        throw new InterruptedIOException();
                    }
                    if (coopClosedByReader) {
                        throw new IOException("Pipe closed");
                    }
                }
                int v = coopBuf[head] & 0xFF;
                head = (head + 1) % coopBuf.length;
                count--;
                notFull.signalAll();
                RewindScheduler.mergeHbClock(writtenHb);
                return v;
            }
        } finally {
            unlockIfHeld();
        }
        return super.read();
    }

    @Override
    public int read(byte[] b, int off, int len) throws IOException {
        if (b == null) {
            throw new NullPointerException();
        }
        if (off < 0 || len < 0 || len > b.length - off) {
            throw new IndexOutOfBoundsException();
        }
        if (len == 0) {
            return 0;
        }
        lock.lock();
        try {
            if (coopConnected) {
                if (coopClosedByReader) {
                    throw new IOException("Pipe closed");
                }
                while (count == 0) {
                    if (coopClosedByWriter) {
                        RewindScheduler.mergeHbClock(writtenHb);
                        return -1;
                    }
                    try {
                        notEmpty.await();
                    } catch (InterruptedException e) {
                        Thread.currentThread().interrupt();
                        throw new InterruptedIOException();
                    }
                    if (coopClosedByReader) {
                        throw new IOException("Pipe closed");
                    }
                }
                int chunk = Math.min(len, count);
                int firstPart = Math.min(chunk, coopBuf.length - head);
                System.arraycopy(coopBuf, head, b, off, firstPart);
                int secondPart = chunk - firstPart;
                if (secondPart > 0) {
                    System.arraycopy(coopBuf, 0, b, off + firstPart, secondPart);
                }
                head = (head + chunk) % coopBuf.length;
                count -= chunk;
                notFull.signalAll();
                RewindScheduler.mergeHbClock(writtenHb);
                return chunk;
            }
        } finally {
            unlockIfHeld();
        }
        return super.read(b, off, len);
    }

    @Override
    public int available() throws IOException {
        lock.lock();
        try {
            if (coopConnected) {
                return coopClosedByReader ? 0 : count;
            }
        } finally {
            unlockIfHeld();
        }
        return super.available();
    }

    @Override
    public void close() throws IOException {
        lock.lock();
        try {
            if (coopConnected) {
                coopClosedByReader = true;
                count = 0;
                head = 0;
                tail = 0;
                notFull.signalAll();
                notEmpty.signalAll();
            }
        } finally {
            unlockIfHeld();
        }
        super.close();
    }
}
