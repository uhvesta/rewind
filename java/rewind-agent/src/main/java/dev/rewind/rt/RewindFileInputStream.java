package dev.rewind.rt;

import java.io.File;
import java.io.FileDescriptor;
import java.io.FileInputStream;
import java.io.FileNotFoundException;

/**
 * FileInputStream subclass that audits filesystem reads under hermeticFs.
 */
public class RewindFileInputStream extends FileInputStream {

    public RewindFileInputStream(String name) throws FileNotFoundException {
        super(RewindHooks.auditFsReadPath(name));
    }

    public RewindFileInputStream(File file) throws FileNotFoundException {
        super(RewindHooks.auditFsReadFile(file));
    }

    public RewindFileInputStream(FileDescriptor fdObj) {
        super(fdObj);
    }
}
