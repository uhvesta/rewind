package dev.rewind.rt;

import java.io.IOException;
import java.io.PipedInputStream;
import java.io.PipedOutputStream;

/**
 * Cooperative PipedOutputStream subclass paired with RewindPipedInputStream for
 * deterministic blocking writes under RewindScheduler. Falls back to super when
 * connected to a non-Rewind PipedInputStream.
 */
public class RewindPipedOutputStream extends PipedOutputStream {

    // A2:JMM-11: connect/flush bookkeeping only; data publication is modelled in RewindPipedInputStream.
    private final RewindReentrantLock opLock = new RewindReentrantLock(false, true, false);
    private RewindPipedInputStream coopSink = null;
    private boolean fallbackConnected = false;

    private void unlockOpIfHeld() {
        if (opLock.isHeldByCurrentThread()) {
            opLock.unlock();
        }
    }

    public RewindPipedOutputStream() {
        super();
    }

    public RewindPipedOutputStream(PipedInputStream snk) throws IOException {
        super();
        connect(snk);
    }

    @Override
    public void connect(PipedInputStream snk) throws IOException {
        if (snk == null) {
            throw new NullPointerException();
        }
        opLock.lock();
        try {
            if (coopSink != null || fallbackConnected) {
                throw new IOException("Already connected");
            }
            if (snk instanceof RewindPipedInputStream) {
                RewindPipedInputStream rIn = (RewindPipedInputStream) snk;
                rIn.acceptCoopConnection();
                coopSink = rIn;
            } else {
                super.connect(snk);
                fallbackConnected = true;
            }
        } finally {
            unlockOpIfHeld();
        }
    }

    @Override
    public void write(int b) throws IOException {
        RewindPipedInputStream sink = coopSink;
        if (sink != null) {
            sink.coopWriteByte(b);
            return;
        }
        if (!fallbackConnected) {
            throw new IOException("Pipe not connected");
        }
        super.write(b);
    }

    @Override
    public void write(byte[] b, int off, int len) throws IOException {
        RewindPipedInputStream sink = coopSink;
        if (sink != null) {
            if (b == null) {
                throw new NullPointerException();
            }
            if (off < 0 || len < 0 || len > b.length - off) {
                throw new IndexOutOfBoundsException();
            }
            if (len == 0) {
                return;
            }
            sink.coopWriteBytes(b, off, len);
            return;
        }
        if (!fallbackConnected) {
            if (b == null) {
                throw new NullPointerException();
            }
            throw new IOException("Pipe not connected");
        }
        super.write(b, off, len);
    }

    @Override
    public void flush() throws IOException {
        opLock.lock();
        try {
            RewindPipedInputStream sink = coopSink;
            if (sink != null) {
                sink.coopFlush();
                return;
            }
            super.flush();
        } finally {
            unlockOpIfHeld();
        }
    }

    @Override
    public void close() throws IOException {
        RewindPipedInputStream sink = coopSink;
        if (sink != null) {
            sink.coopCloseWriter();
            return;
        }
        super.close();
    }
}
