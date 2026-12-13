package dev.rewind.agent;

import java.io.BufferedOutputStream;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.net.URL;
import java.net.URLClassLoader;
import java.nio.file.AtomicMoveNotSupportedException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.nio.file.StandardCopyOption;
import java.util.ArrayList;
import java.util.Collections;
import java.util.Comparator;
import java.util.Enumeration;
import java.util.List;
import java.util.Map;
import java.util.TreeMap;
import java.util.jar.JarEntry;
import java.util.jar.JarFile;
import java.util.jar.JarOutputStream;
import java.util.stream.Stream;
import java.util.zip.ZipEntry;

/**
 * Offline AOT class-directory and JAR pre-transformer CLI for GraalVM {@code nativeTest}
 * and build-time bytecode instrumentation.
 */
public final class RewindAotTransformer {

    private static final int IO_BUF_SIZE = 8192;

    /** Summary counters for an AOT transformation run. */
    public static final class AotResult {
        public final int classesScanned;
        public final int classesTransformed;
        public final int classesSkipped;
        public final int resourcesCopied;

        public AotResult(
                int classesScanned,
                int classesTransformed,
                int classesSkipped,
                int resourcesCopied
        ) {
            this.classesScanned = classesScanned;
            this.classesTransformed = classesTransformed;
            this.classesSkipped = classesSkipped;
            this.resourcesCopied = resourcesCopied;
        }

        @Override
        public String toString() {
            return "classesScanned=" + classesScanned
                    + ", classesTransformed=" + classesTransformed
                    + ", classesSkipped=" + classesSkipped
                    + ", resourcesCopied=" + resourcesCopied;
        }
    }

    private RewindAotTransformer() {
    }

    public static void main(String[] args) throws Exception {
        StringBuilder excludeSb = new StringBuilder();
        StringBuilder includeSb = new StringBuilder();
        List<String> positional = new ArrayList<String>();

        for (String arg : args) {
            if (arg == null) {
                continue;
            }
            if (arg.startsWith("--exclude=")) {
                appendArg(excludeSb, arg.substring("--exclude=".length()));
            } else if (arg.startsWith("--include=")) {
                appendArg(includeSb, arg.substring("--include=".length()));
            } else if ("--help".equals(arg) || "-h".equals(arg)) {
                printUsage(System.out);
                return;
            } else {
                positional.add(arg);
            }
        }

        if (positional.size() != 2) {
            printUsage(System.err);
            System.exit(2);
            return;
        }

        Path inPath = Paths.get(positional.get(0));
        Path outPath = Paths.get(positional.get(1));
        AotResult result = transformPath(inPath, outPath, excludeSb.toString(), includeSb.toString());
        System.out.println("[rewind-aot] " + inPath + " -> " + outPath + " (" + result + ")");
    }

    public static AotResult transformPath(Path input, Path output) throws IOException {
        return transformPath(input, output, "", "");
    }

    public static AotResult transformPath(
            Path input,
            Path output,
            String excludeArg,
            String includeArg
    ) throws IOException {
        if (input == null || output == null) {
            throw new IOException("input and output paths must not be null");
        }
        if (!Files.exists(input)) {
            throw new IOException("Input path does not exist: " + input);
        }
        RewindClassTransformer transformer = new RewindClassTransformer(
                Collections.<String>emptySet(),
                excludeArg != null ? excludeArg : "",
                includeArg != null ? includeArg : ""
        );
        try (URLClassLoader loader = createLoader(input)) {
            if (Files.isDirectory(input)) {
                return transformDirectory(input, output, transformer, loader);
            }
            return transformJar(input, output, transformer, loader);
        }
    }

    public static AotResult transformDirectory(Path inputDir, Path outputDir) throws IOException {
        if (inputDir == null || outputDir == null) {
            throw new IOException("inputDir and outputDir must not be null");
        }
        RewindClassTransformer transformer =
                new RewindClassTransformer(Collections.<String>emptySet(), "", "");
        try (URLClassLoader loader = createLoader(inputDir)) {
            return transformDirectory(inputDir, outputDir, transformer, loader);
        }
    }

    public static AotResult transformDirectory(
            Path inputDir,
            Path outputDir,
            RewindClassTransformer transformer,
            ClassLoader loader
    ) throws IOException {
        if (inputDir == null || outputDir == null) {
            throw new IOException("inputDir and outputDir must not be null");
        }
        if (!Files.isDirectory(inputDir)) {
            throw new IOException("Input directory does not exist: " + inputDir);
        }
        Files.createDirectories(outputDir);

        final List<Path> files = new ArrayList<Path>();
        try (Stream<Path> walk = Files.walk(inputDir)) {
            walk.filter(p -> Files.isRegularFile(p)).forEach(files::add);
        }
        Collections.sort(files, Comparator.comparing(p -> normalizeRelativePath(inputDir, p)));

        int classesScanned = 0;
        int classesTransformed = 0;
        int classesSkipped = 0;
        int resourcesCopied = 0;

        for (Path src : files) {
            String relStr = normalizeRelativePath(inputDir, src);
            Path dst = outputDir.resolve(relStr);
            Path parent = dst.getParent();
            if (parent != null) {
                Files.createDirectories(parent);
            }
            if (isTransformableClassEntry(relStr)) {
                classesScanned++;
                byte[] rawBytes = Files.readAllBytes(src);
                String internalName = extractInternalClassName(relStr);
                byte[] transformed = transformer != null
                        ? transformer.transform(loader, internalName, null, null, rawBytes)
                        : null;
                if (transformed != null) {
                    Files.write(dst, transformed);
                    classesTransformed++;
                } else {
                    Files.write(dst, rawBytes);
                    classesSkipped++;
                }
            } else {
                Files.copy(src, dst, StandardCopyOption.REPLACE_EXISTING);
                resourcesCopied++;
            }
        }
        return new AotResult(classesScanned, classesTransformed, classesSkipped, resourcesCopied);
    }

    public static AotResult transformJar(Path inputJar, Path outputJar) throws IOException {
        if (inputJar == null || outputJar == null) {
            throw new IOException("inputJar and outputJar must not be null");
        }
        RewindClassTransformer transformer =
                new RewindClassTransformer(Collections.<String>emptySet(), "", "");
        try (URLClassLoader loader = createLoader(inputJar)) {
            return transformJar(inputJar, outputJar, transformer, loader);
        }
    }

    public static AotResult transformJar(
            Path inputJar,
            Path outputJar,
            RewindClassTransformer transformer,
            ClassLoader loader
    ) throws IOException {
        if (inputJar == null || outputJar == null) {
            throw new IOException("inputJar and outputJar must not be null");
        }
        if (!Files.isRegularFile(inputJar)) {
            throw new IOException("Input JAR does not exist: " + inputJar);
        }
        Path absOut = outputJar.toAbsolutePath().normalize();
        Path parentDir = absOut.getParent();
        if (parentDir != null) {
            Files.createDirectories(parentDir);
        }

        TreeMap<String, byte[]> sortedEntries = new TreeMap<String, byte[]>();
        byte[] buf = new byte[IO_BUF_SIZE];
        int classesScanned = 0;
        int classesTransformed = 0;
        int classesSkipped = 0;
        int resourcesCopied = 0;

        try (JarFile jf = new JarFile(inputJar.toFile())) {
            Enumeration<JarEntry> entries = jf.entries();
            while (entries.hasMoreElements()) {
                JarEntry entry = entries.nextElement();
                if (entry.isDirectory()) {
                    continue;
                }
                String name = entry.getName();
                byte[] rawBytes = readEntryBytes(jf, entry, buf);
                if (isTransformableClassEntry(name)) {
                    classesScanned++;
                    String internalName = extractInternalClassName(name);
                    byte[] transformed = transformer != null
                            ? transformer.transform(loader, internalName, null, null, rawBytes)
                            : null;
                    if (transformed != null) {
                        sortedEntries.put(name, transformed);
                        classesTransformed++;
                    } else {
                        sortedEntries.put(name, rawBytes);
                        classesSkipped++;
                    }
                } else {
                    sortedEntries.put(name, rawBytes);
                    resourcesCopied++;
                }
            }
        }

        Path tempDir = parentDir != null ? parentDir : Paths.get(".");
        Path tempFile = Files.createTempFile(tempDir, "rewind-aot-", ".jar.tmp");
        try {
            try (JarOutputStream out = new JarOutputStream(
                    new BufferedOutputStream(Files.newOutputStream(tempFile)))) {
                for (Map.Entry<String, byte[]> entry : sortedEntries.entrySet()) {
                    JarEntry je = new JarEntry(entry.getKey());
                    je.setTime(0L);
                    out.putNextEntry(je);
                    byte[] data = entry.getValue();
                    if (data.length > 0) {
                        out.write(data);
                    }
                    out.closeEntry();
                }
            }
            try {
                Files.move(tempFile, absOut, StandardCopyOption.ATOMIC_MOVE, StandardCopyOption.REPLACE_EXISTING);
            } catch (AtomicMoveNotSupportedException ignored) {
                Files.move(tempFile, absOut, StandardCopyOption.REPLACE_EXISTING);
            }
        } finally {
            Files.deleteIfExists(tempFile);
        }
        return new AotResult(classesScanned, classesTransformed, classesSkipped, resourcesCopied);
    }

    private static URLClassLoader createLoader(Path input) throws IOException {
        URL url = input.toUri().toURL();
        ClassLoader parent = RewindAotTransformer.class.getClassLoader();
        return new URLClassLoader(new URL[]{url}, parent);
    }

    private static String normalizeRelativePath(Path root, Path file) {
        return root.relativize(file).toString().replace('\\', '/');
    }

    private static boolean isTransformableClassEntry(String entryName) {
        if (entryName == null || !entryName.endsWith(".class")) {
            return false;
        }
        return !"module-info.class".equals(entryName) && !entryName.endsWith("/module-info.class");
    }

    private static String extractInternalClassName(String entryName) {
        String trimmed = entryName;
        if (trimmed.startsWith("META-INF/versions/")) {
            int verStart = "META-INF/versions/".length();
            int slash = trimmed.indexOf('/', verStart);
            if (slash > verStart) {
                trimmed = trimmed.substring(slash + 1);
            }
        }
        return trimmed.substring(0, trimmed.length() - ".class".length());
    }

    private static byte[] readEntryBytes(JarFile jf, ZipEntry entry, byte[] buf) throws IOException {
        long size = entry.getSize();
        int initialCap = (size > 0L && size < Integer.MAX_VALUE) ? (int) size : 1024;
        ByteArrayOutputStream baos = new ByteArrayOutputStream(initialCap);
        try (InputStream in = jf.getInputStream(entry)) {
            int n;
            while ((n = in.read(buf)) >= 0) {
                if (n > 0) {
                    baos.write(buf, 0, n);
                }
            }
        }
        return baos.toByteArray();
    }

    private static void appendArg(StringBuilder sb, String value) {
        if (value == null || value.isEmpty()) {
            return;
        }
        if (sb.length() > 0) {
            sb.append(',');
        }
        sb.append(value);
    }

    private static void printUsage(java.io.PrintStream out) {
        out.println("Usage: dev.rewind.agent.RewindAotTransformer [--exclude=...] [--include=...] <inDirOrJar> <outDirOrJar>");
    }
}
