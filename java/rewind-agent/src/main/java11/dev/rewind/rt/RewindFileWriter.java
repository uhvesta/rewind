package dev.rewind.rt;

import java.io.File;
import java.io.FileDescriptor;
import java.io.FileWriter;
import java.io.IOException;
import java.nio.charset.Charset;

/**
 * Java 11+ MRJAR {@link FileWriter} subclass that audits filesystem writes under hermeticFs
 * and preserves the Java 11 {@link Charset} constructors.
 */
public class RewindFileWriter extends FileWriter {

    public RewindFileWriter(String fileName) throws IOException {
        super(RewindHooks.auditFsWritePath(fileName));
    }

    public RewindFileWriter(String fileName, boolean append) throws IOException {
        super(RewindHooks.auditFsWritePath(fileName), append);
    }

    public RewindFileWriter(File file) throws IOException {
        super(RewindHooks.auditFsWriteFile(file));
    }

    public RewindFileWriter(File file, boolean append) throws IOException {
        super(RewindHooks.auditFsWriteFile(file), append);
    }

    public RewindFileWriter(FileDescriptor fd) {
        super(fd);
    }

    public RewindFileWriter(String fileName, Charset charset) throws IOException {
        super(RewindHooks.auditFsWritePath(fileName), charset);
    }

    public RewindFileWriter(String fileName, Charset charset, boolean append) throws IOException {
        super(RewindHooks.auditFsWritePath(fileName), charset, append);
    }

    public RewindFileWriter(File file, Charset charset) throws IOException {
        super(RewindHooks.auditFsWriteFile(file), charset);
    }

    public RewindFileWriter(File file, Charset charset, boolean append) throws IOException {
        super(RewindHooks.auditFsWriteFile(file), charset, append);
    }
}
