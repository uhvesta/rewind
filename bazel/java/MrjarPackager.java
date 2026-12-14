package dev.rewind.build;

import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.commons.ClassRemapper;
import org.objectweb.asm.commons.Remapper;

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.time.LocalDateTime;
import java.util.ArrayList;
import java.util.Enumeration;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.TreeMap;
import java.util.TreeSet;
import java.util.zip.ZipEntry;
import java.util.zip.ZipFile;
import java.util.zip.ZipOutputStream;

/**
 * Deterministic multi-release JAR (MRJAR) packager and ASM bytecode relocator for Bazel.
 */
public final class MrjarPackager {
    // Fixed local DOS timestamp (1980-01-02 00:00:00) for timezone-independent, bit-reproducible JARs.
    private static final LocalDateTime FIXED_ZIP_LOCAL_TIME = LocalDateTime.of(1980, 1, 2, 0, 0, 0);

    public static void main(String[] args) throws Exception {
        Path output = null;
        List<Path> baseJars = new ArrayList<>();
        Map<Integer, List<Path>> versionedJars = new TreeMap<>();
        List<Path> mergeJars = new ArrayList<>();
        Map<String, String> relocations = new LinkedHashMap<>();
        List<String> excludes = new ArrayList<>();
        List<String> includes = new ArrayList<>();
        Map<String, String> manifest = new LinkedHashMap<>();
        Map<String, Path> extraFiles = new LinkedHashMap<>();
        String rtClassListPrefix = null;
        String rtClassListPath = "META-INF/rewind-rt-classes.txt";

        for (int i = 0; i < args.length; i++) {
            String flag = args[i];
            switch (flag) {
                case "--output":
                    output = Paths.get(args[++i]);
                    break;
                case "--base":
                    baseJars.add(Paths.get(args[++i]));
                    break;
                case "--versioned": {
                    String spec = args[++i];
                    int eq = spec.indexOf('=');
                    int ver = Integer.parseInt(spec.substring(0, eq));
                    Path jar = Paths.get(spec.substring(eq + 1));
                    versionedJars.computeIfAbsent(ver, k -> new ArrayList<>()).add(jar);
                    break;
                }
                case "--merge":
                    mergeJars.add(Paths.get(args[++i]));
                    break;
                case "--relocate": {
                    String spec = args[++i];
                    int eq = spec.indexOf('=');
                    relocations.put(spec.substring(0, eq), spec.substring(eq + 1));
                    break;
                }
                case "--exclude":
                    excludes.add(args[++i]);
                    break;
                case "--include":
                    includes.add(args[++i]);
                    break;
                case "--manifest": {
                    String spec = args[++i];
                    int eq = spec.indexOf('=');
                    manifest.put(spec.substring(0, eq), spec.substring(eq + 1));
                    break;
                }
                case "--extra-file": {
                    String spec = args[++i];
                    int eq = spec.indexOf('=');
                    extraFiles.put(spec.substring(0, eq), Paths.get(spec.substring(eq + 1)));
                    break;
                }
                case "--rt-class-list-prefix":
                    rtClassListPrefix = args[++i];
                    break;
                case "--rt-class-list-path":
                    rtClassListPath = args[++i];
                    break;
                default:
                    throw new IllegalArgumentException("Unknown flag: " + flag);
            }
        }
        if (output == null) {
            throw new IllegalArgumentException("--output is required");
        }

        Remapper remapper = relocations.isEmpty() ? null : new PrefixRemapper(relocations);
        TreeMap<String, byte[]> entries = new TreeMap<>();
        TreeSet<String> rtClassNames = new TreeSet<>();

        for (Path jar : baseJars) {
            addJarEntries(jar, "", remapper, excludes, includes, entries, rtClassListPrefix, rtClassNames);
        }
        for (Map.Entry<Integer, List<Path>> verEntry : versionedJars.entrySet()) {
            String prefix = "META-INF/versions/" + verEntry.getKey() + "/";
            for (Path jar : verEntry.getValue()) {
                addJarEntries(jar, prefix, remapper, excludes, includes, entries, rtClassListPrefix, rtClassNames);
            }
        }
        for (Path jar : mergeJars) {
            addJarEntries(jar, "", remapper, excludes, includes, entries, null, null);
        }
        for (Map.Entry<String, Path> extra : extraFiles.entrySet()) {
            entries.put(extra.getKey(), Files.readAllBytes(extra.getValue()));
        }

        if (rtClassListPrefix != null) {
            StringBuilder sb = new StringBuilder();
            for (String cls : rtClassNames) {
                sb.append(cls).append('\n');
            }
            entries.put(rtClassListPath, sb.toString().getBytes(StandardCharsets.UTF_8));
        }

        StringBuilder mf = new StringBuilder();
        mf.append("Manifest-Version: 1.0\r\n");
        for (Map.Entry<String, String> kv : manifest.entrySet()) {
            mf.append(kv.getKey()).append(": ").append(kv.getValue()).append("\r\n");
        }
        mf.append("\r\n");
        entries.put("META-INF/MANIFEST.MF", mf.toString().getBytes(StandardCharsets.UTF_8));

        if (output.getParent() != null) {
            Files.createDirectories(output.getParent());
        }
        try (OutputStream fos = Files.newOutputStream(output);
             ZipOutputStream zos = new ZipOutputStream(fos)) {
            // Write MANIFEST.MF first per JAR spec.
            writeEntry(zos, "META-INF/MANIFEST.MF", entries.get("META-INF/MANIFEST.MF"));
            for (Map.Entry<String, byte[]> entry : entries.entrySet()) {
                if ("META-INF/MANIFEST.MF".equals(entry.getKey())) {
                    continue;
                }
                writeEntry(zos, entry.getKey(), entry.getValue());
            }
        }
    }

    private static void addJarEntries(
            Path jarPath,
            String entryPrefix,
            Remapper remapper,
            List<String> excludes,
            List<String> includes,
            TreeMap<String, byte[]> entries,
            String rtClassListPrefix,
            TreeSet<String> rtClassNames
    ) throws IOException {
        try (ZipFile zf = new ZipFile(jarPath.toFile())) {
            Enumeration<? extends ZipEntry> en = zf.entries();
            while (en.hasMoreElements()) {
                ZipEntry ze = en.nextElement();
                if (ze.isDirectory()) {
                    continue;
                }
                String name = ze.getName();
                if ("META-INF/MANIFEST.MF".equals(name) || "module-info.class".equals(name)) {
                    continue;
                }
                if (name.startsWith("META-INF/") && (name.endsWith(".SF") || name.endsWith(".DSA") || name.endsWith(".RSA"))) {
                    continue;
                }
                if (!includes.isEmpty() && !matchesAny(name, includes)) {
                    continue;
                }
                if (matchesAny(name, excludes)) {
                    continue;
                }
                if (rtClassListPrefix != null
                        && name.startsWith(rtClassListPrefix)
                        && name.endsWith(".class")
                        && !name.endsWith("/module-info.class")) {
                    String fqcn = name.substring(0, name.length() - ".class".length()).replace('/', '.');
                    rtClassNames.add(fqcn);
                }
                byte[] bytes = readAllBytes(zf, ze);
                String outName = name;
                if (remapper != null && name.endsWith(".class")) {
                    String internal = name.substring(0, name.length() - ".class".length());
                    String mapped = remapper.map(internal);
                    outName = mapped + ".class";
                    ClassReader cr = new ClassReader(bytes);
                    ClassWriter cw = new ClassWriter(0);
                    ClassRemapper remappingVisitor = new ClassRemapper(cw, remapper);
                    cr.accept(remappingVisitor, ClassReader.EXPAND_FRAMES);
                    bytes = cw.toByteArray();
                }
                entries.put(entryPrefix + outName, bytes);
            }
        }
    }

    private static boolean matchesAny(String name, List<String> patterns) {
        for (String p : patterns) {
            if (p.endsWith("/")) {
                if (name.startsWith(p)) {
                    return true;
                }
            } else if (name.equals(p)) {
                return true;
            }
        }
        return false;
    }

    private static byte[] readAllBytes(ZipFile zf, ZipEntry ze) throws IOException {
        try (InputStream is = zf.getInputStream(ze);
             ByteArrayOutputStream baos = new ByteArrayOutputStream()) {
            byte[] buf = new byte[8192];
            int n;
            while ((n = is.read(buf)) >= 0) {
                baos.write(buf, 0, n);
            }
            return baos.toByteArray();
        }
    }

    private static void writeEntry(ZipOutputStream zos, String name, byte[] bytes) throws IOException {
        ZipEntry ze = new ZipEntry(name);
        ze.setTimeLocal(FIXED_ZIP_LOCAL_TIME);
        zos.putNextEntry(ze);
        zos.write(bytes);
        zos.closeEntry();
    }

    private static final class PrefixRemapper extends Remapper {
        private final Map<String, String> relocations;

        PrefixRemapper(Map<String, String> relocations) {
            this.relocations = relocations;
        }

        @Override
        public String map(String internalName) {
            for (Map.Entry<String, String> entry : relocations.entrySet()) {
                String from = entry.getKey();
                if (internalName.equals(from) || internalName.startsWith(from + "/")) {
                    return entry.getValue() + internalName.substring(from.length());
                }
            }
            return internalName;
        }
    }
}
