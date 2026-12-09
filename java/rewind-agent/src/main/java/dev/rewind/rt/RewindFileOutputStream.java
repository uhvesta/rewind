package dev.rewind.rt;

import java.io.File;
import java.io.FileDescriptor;
import java.io.FileNotFoundException;
import java.io.FileOutputStream;

/**
 * FileOutputStream subclass that audits filesystem writes under hermeticFs.
 */
public class RewindFileOutputStream extends FileOutputStream {

    public RewindFileOutputStream(String name) throws FileNotFoundException {
        super(RewindHooks.auditFsWritePath(name));
    }

    public RewindFileOutputStream(String name, boolean append) throws FileNotFoundException {
        super(RewindHooks.auditFsWritePath(name), append);
    }

    public RewindFileOutputStream(File file) throws FileNotFoundException {
        super(RewindHooks.auditFsWriteFile(file));
    }

    public RewindFileOutputStream(File file, boolean append) throws FileNotFoundException {
        super(RewindHooks.auditFsWriteFile(file), append);
    }

    public RewindFileOutputStream(FileDescriptor fdObj) {
        super(fdObj);
    }
}
