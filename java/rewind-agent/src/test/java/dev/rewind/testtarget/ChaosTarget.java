package dev.rewind.testtarget;

import java.io.BufferedReader;
import java.io.BufferedWriter;
import java.io.File;
import java.io.FileFilter;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.FileReader;
import java.io.FileWriter;
import java.io.FilenameFilter;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.io.RandomAccessFile;
import java.lang.ref.WeakReference;
import java.net.InetSocketAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.ByteBuffer;
import java.nio.channels.DatagramChannel;
import java.nio.channels.FileChannel;
import java.nio.channels.SeekableByteChannel;
import java.nio.channels.ServerSocketChannel;
import java.nio.channels.SocketChannel;
import java.nio.charset.StandardCharsets;
import java.nio.file.DirectoryStream;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardOpenOption;
import java.time.Instant;
import java.time.LocalDate;
import java.time.ZonedDateTime;
import java.util.ArrayList;
import java.util.Date;
import java.util.List;
import java.util.concurrent.atomic.AtomicReference;
import java.util.function.Function;
import java.util.stream.Collectors;
import java.util.stream.Stream;

/**
 * Instrumented test target exercising clockChaos, listdirShuffle, hermeticFs,
 * gcChaos, subprocess orphan detection, hardcoded bind(), and tcp_partial_read.
 */
public final class ChaosTarget {
    private ChaosTarget() {}

    // ---- Clock ----

    public static long readMillis() {
        return System.currentTimeMillis();
    }

    public static Instant readInstant() {
        return Instant.now();
    }

    public static long readNano() {
        return System.nanoTime();
    }

    public static long readNewDateMillis() {
        return new Date().getTime();
    }

    public static LocalDate readLocalDate() {
        return LocalDate.now();
    }

    public static ZonedDateTime readZonedDateTime() {
        return ZonedDateTime.now();
    }

    // ---- Listdir ----

    public static String[] listNames(File dir) {
        return dir.list();
    }

    public static String[] listNamesFiltered(File dir, FilenameFilter filter) {
        return dir.list(filter);
    }

    public static List<String> listFileNames(File dir) {
        File[] files = dir.listFiles();
        if (files == null) return null;
        List<String> out = new ArrayList<>();
        for (File f : files) out.add(f.getName());
        return out;
    }

    public static List<String> listFileNamesFiltered(File dir, FilenameFilter filter) {
        File[] files = dir.listFiles(filter);
        if (files == null) return null;
        List<String> out = new ArrayList<>();
        for (File f : files) out.add(f.getName());
        return out;
    }

    public static List<String> listFileNamesFileFilter(File dir, FileFilter filter) {
        File[] files = dir.listFiles(filter);
        if (files == null) return null;
        List<String> out = new ArrayList<>();
        for (File f : files) out.add(f.getName());
        return out;
    }

    public static List<String> listFilesMethodRef(File dir) {
        Function<File, File[]> fn = File::listFiles;
        File[] files = fn.apply(dir);
        if (files == null) return null;
        List<String> out = new ArrayList<>();
        for (File f : files) out.add(f.getName());
        return out;
    }

    public static List<String> filesListNames(Path dir) throws IOException {
        try (Stream<Path> s = Files.list(dir)) {
            return s.map(p -> p.getFileName().toString()).collect(Collectors.toList());
        }
    }

    public static List<String> newDirStreamNames(Path dir) throws IOException {
        List<String> out = new ArrayList<>();
        try (DirectoryStream<Path> ds = Files.newDirectoryStream(dir)) {
            for (Path p : ds) out.add(p.getFileName().toString());
        }
        return out;
    }

    public static List<String> newDirStreamGlob(Path dir, String glob) throws IOException {
        List<String> out = new ArrayList<>();
        try (DirectoryStream<Path> ds = Files.newDirectoryStream(dir, glob)) {
            for (Path p : ds) out.add(p.getFileName().toString());
        }
        return out;
    }

    public static List<String> newDirStreamFilter(Path dir) throws IOException {
        List<String> out = new ArrayList<>();
        try (DirectoryStream<Path> ds = Files.newDirectoryStream(dir, entry -> true)) {
            for (Path p : ds) out.add(p.getFileName().toString());
        }
        return out;
    }

    // ---- Hermetic FS ----

    public static String readStringNio(Path p) throws IOException {
        return Files.readString(p);
    }

    public static byte[] readAllBytesNio(Path p) throws IOException {
        return Files.readAllBytes(p);
    }

    public static List<String> readAllLinesNio(Path p) throws IOException {
        return Files.readAllLines(p);
    }

    public static long linesCountNio(Path p) throws IOException {
        try (Stream<String> s = Files.lines(p)) {
            return s.count();
        }
    }

    public static String bufferedReaderLineNio(Path p) throws IOException {
        try (BufferedReader br = Files.newBufferedReader(p)) {
            return br.readLine();
        }
    }

    public static int inputStreamReadNio(Path p) throws IOException {
        try (InputStream in = Files.newInputStream(p)) {
            return in.read();
        }
    }

    public static long byteChannelReadNio(Path p) throws IOException {
        try (SeekableByteChannel ch = Files.newByteChannel(p, StandardOpenOption.READ)) {
            return ch.size();
        }
    }

    public static long fileChannelRead(Path p) throws IOException {
        try (FileChannel ch = FileChannel.open(p, StandardOpenOption.READ)) {
            return ch.size();
        }
    }

    public static void writeStringNio(Path p, String content) throws IOException {
        Files.writeString(p, content);
    }

    public static void writeBytesNio(Path p, byte[] bytes) throws IOException {
        Files.write(p, bytes);
    }

    public static void bufferedWriterNio(Path p, String content) throws IOException {
        try (BufferedWriter bw = Files.newBufferedWriter(p)) {
            bw.write(content);
        }
    }

    public static void outputStreamWriteNio(Path p, byte[] bytes) throws IOException {
        try (OutputStream out = Files.newOutputStream(p)) {
            out.write(bytes);
        }
    }

    public static void createDirectoryNio(Path p) throws IOException {
        Files.createDirectory(p);
    }

    public static void createDirectoriesNio(Path p) throws IOException {
        Files.createDirectories(p);
    }

    public static boolean deleteIfExistsNio(Path p) throws IOException {
        return Files.deleteIfExists(p);
    }

    public static void deleteNio(Path p) throws IOException {
        Files.delete(p);
    }

    public static void copyNio(Path src, Path dst) throws IOException {
        Files.copy(src, dst);
    }

    public static void moveNio(Path src, Path dst) throws IOException {
        Files.move(src, dst);
    }

    public static boolean fileCreateNewFile(File f) throws IOException {
        return f.createNewFile();
    }

    public static boolean fileMkdir(File f) {
        return f.mkdir();
    }

    public static boolean fileDelete(File f) {
        return f.delete();
    }

    public static boolean fileRenameTo(File src, File dst) {
        return src.renameTo(dst);
    }

    public static int openFileInputStream(String path) throws IOException {
        try (FileInputStream fis = new FileInputStream(path)) {
            return fis.read();
        }
    }

    public static void openFileOutputStream(String path, byte[] data) throws IOException {
        try (FileOutputStream fos = new FileOutputStream(path)) {
            fos.write(data);
        }
    }

    public static int openFileReader(String path) throws IOException {
        try (FileReader fr = new FileReader(path)) {
            return fr.read();
        }
    }

    public static void openFileWriter(String path, String s) throws IOException {
        try (FileWriter fw = new FileWriter(path)) {
            fw.write(s);
        }
    }

    public static long openRandomAccessFile(String path, String mode) throws IOException {
        try (RandomAccessFile raf = new RandomAccessFile(path, mode)) {
            return raf.length();
        }
    }

    // ---- GC Chaos ----

    public static boolean exerciseWeakRefEviction(int iterations) {
        WeakReference<byte[]> ref = new WeakReference<>(new byte[256 * 1024]);
        int sink = 0;
        for (int i = 0; i < iterations; i++) {
            byte[] tmp = new byte[1024];
            tmp[0] = (byte) i;
            sink += tmp[0];
            if (ref.get() == null && i > 10) {
                return sink != Integer.MIN_VALUE;
            }
        }
        return ref.get() == null;
    }

    public static boolean multiThreadGcChaosWithLock() throws Exception {
        Object lock = new Object();
        AtomicReference<WeakReference<byte[]>> refHolder = new AtomicReference<>(
                new WeakReference<>(new byte[128 * 1024]));
        Thread t = new Thread(() -> {
            for (int i = 0; i < 60; i++) {
                synchronized (lock) {
                    byte[] junk = new byte[512];
                    junk[0] = (byte) i;
                }
            }
        });
        t.start();
        for (int i = 0; i < 60; i++) {
            synchronized (lock) {
                byte[] junk = new byte[512];
                junk[0] = (byte) i;
            }
        }
        t.join();
        return refHolder.get().get() == null;
    }

    // ---- Subprocess & Network ----

    public static Process spawnShellCommand(String script) throws IOException {
        return new ProcessBuilder("/bin/sh", "-c", script).start();
    }

    public static void bindSocket(int port) throws IOException {
        try (Socket s = new Socket()) {
            s.bind(new InetSocketAddress("127.0.0.1", port));
        }
    }

    public static int bindServerSocket(int port) throws IOException {
        try (ServerSocket ss = new ServerSocket()) {
            ss.bind(new InetSocketAddress("127.0.0.1", port));
            return ss.getLocalPort();
        }
    }

    public static int newServerSocketCtor(int port) throws IOException {
        try (ServerSocket ss = new ServerSocket(port)) {
            return ss.getLocalPort();
        }
    }

    public static int bindServerSocketChannel(int port) throws IOException {
        try (ServerSocketChannel ssc = ServerSocketChannel.open()) {
            ssc.bind(new InetSocketAddress("127.0.0.1", port));
            return ((InetSocketAddress) ssc.getLocalAddress()).getPort();
        }
    }

    public static int bindSocketChannel(int port) throws IOException {
        try (SocketChannel sc = SocketChannel.open()) {
            sc.bind(new InetSocketAddress("127.0.0.1", port));
            return ((InetSocketAddress) sc.getLocalAddress()).getPort();
        }
    }

    public static int bindDatagramChannel(int port) throws IOException {
        try (DatagramChannel dc = DatagramChannel.open()) {
            dc.bind(new InetSocketAddress("127.0.0.1", port));
            return ((InetSocketAddress) dc.getLocalAddress()).getPort();
        }
    }

    public static int bindExistingDatagramChannel(DatagramChannel dc, int port) throws IOException {
        dc.bind(new InetSocketAddress("127.0.0.1", port));
        return ((InetSocketAddress) dc.getLocalAddress()).getPort();
    }

    public static String readSocketSingleCall(int port, int bufLen) throws IOException {
        try (Socket s = new Socket()) {
            s.connect(new InetSocketAddress("127.0.0.1", port));
            byte[] buf = new byte[bufLen];
            int n = s.getInputStream().read(buf);
            return n <= 0 ? "" : new String(buf, 0, n, StandardCharsets.UTF_8);
        }
    }

    public static String readSocketChannelSingleCall(int port, int bufLen) throws IOException {
        try (SocketChannel sc = SocketChannel.open()) {
            sc.connect(new InetSocketAddress("127.0.0.1", port));
            ByteBuffer buf = ByteBuffer.allocate(bufLen);
            int n = sc.read(buf);
            if (n <= 0) return "";
            buf.flip();
            byte[] bytes = new byte[buf.remaining()];
            buf.get(bytes);
            return new String(bytes, StandardCharsets.UTF_8);
        }
    }
}
