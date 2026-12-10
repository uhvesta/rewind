package dev.rewind.rt;

import java.io.File;
import java.io.FileDescriptor;
import java.io.FileNotFoundException;
import java.io.FileReader;

/**
 * FileReader subclass that audits filesystem reads under hermeticFs.
 */
public class RewindFileReader extends FileReader {

    public RewindFileReader(String fileName) throws FileNotFoundException {
        super(RewindHooks.auditFsReadPath(fileName));
    }

    public RewindFileReader(File file) throws FileNotFoundException {
        super(RewindHooks.auditFsReadFile(file));
    }

    public RewindFileReader(FileDescriptor fd) {
        super(fd);
    }
}
