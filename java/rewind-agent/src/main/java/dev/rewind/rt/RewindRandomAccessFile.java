package dev.rewind.rt;

import java.io.File;
import java.io.FileNotFoundException;
import java.io.RandomAccessFile;

/**
 * RandomAccessFile subclass that audits filesystem reads/writes under hermeticFs.
 */
public class RewindRandomAccessFile extends RandomAccessFile {

    public RewindRandomAccessFile(String name, String mode) throws FileNotFoundException {
        super(RewindHooks.auditFsRandomAccess(name, mode), mode);
    }

    public RewindRandomAccessFile(File file, String mode) throws FileNotFoundException {
        super(RewindHooks.auditFsRandomAccess(file, mode), mode);
    }
}
