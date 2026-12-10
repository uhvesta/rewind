package dev.rewind.agent;

import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.lang.instrument.Instrumentation;
import java.net.URI;
import java.nio.file.AtomicMoveNotSupportedException;
import java.nio.file.FileSystems;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.nio.file.StandardCopyOption;
import java.nio.file.attribute.PosixFilePermission;
import java.nio.file.attribute.PosixFilePermissions;
import java.security.MessageDigest;
import java.util.Enumeration;
import java.util.Set;
import java.util.jar.JarEntry;
import java.util.jar.JarFile;
import java.util.jar.JarOutputStream;

/**
 * JVM -javaagent premain entrypoint.
 * Extracts dev.rewind.rt.* into a minimal bootstrap jar and appends it to BootstrapClassLoader
 * so dev.rewind.rt.* is a single bootstrap-loaded singleton across all classloaders,
 * then registers RewindClassTransformer.
 */
public final class RewindAgent {
    private static final boolean POSIX_SUPPORTED =
            FileSystems.getDefault().supportedFileAttributeViews().contains("posix");
    private static final Set<PosixFilePermission> DIR_PERMS =
            PosixFilePermissions.fromString("rwx------");
    private static final Set<PosixFilePermission> FILE_PERMS =
            PosixFilePermissions.fromString("rw-------");
    private static volatile String cachedFingerprint;

    private RewindAgent() {}

    public static String getAgentFingerprint() {
        String cached = cachedFingerprint;
        if (cached != null) {
            return cached;
        }
        String fp = computeAgentFingerprint();
        cachedFingerprint = fp;
        return fp;
    }

    private static String computeAgentFingerprint() {
        try {
            java.security.CodeSource cs = RewindAgent.class.getProtectionDomain().getCodeSource();
            if (cs != null && cs.getLocation() != null) {
                URI location = cs.getLocation().toURI();
                if ("file".equalsIgnoreCase(location.getScheme())) {
                    File agentFile = new File(location);
                    if (agentFile.isFile()) {
                        return sha256Hex(agentFile.toPath());
                    }
                }
            }
        } catch (Throwable ignored) {
            // Fall back cleanly when running unpacked or from a non-file code source.
        }
        return "dev-v1";
    }

    public static void premain(String agentArgs, Instrumentation inst) {
        try {
            URI location = RewindAgent.class.getProtectionDomain().getCodeSource().getLocation().toURI();
            File agentFile = new File(location);
            if (agentFile.isFile()) {
                File bootJar = extractRtBootstrapJar(agentFile);
                inst.appendToBootstrapClassLoaderSearch(new JarFile(bootJar));
            }
        } catch (Throwable t) {
            System.err.println("[rewind-agent] Warning: failed to append rt bootstrap jar: " + t);
        }
        inst.addTransformer(new RewindClassTransformer(), false);
    }

    static File extractRtBootstrapJar(File agentFile) throws Exception {
        String rewindHome = System.getenv("REWIND_HOME");
        String home = System.getenv("HOME");
        if (home == null || home.isBlank()) {
            home = System.getProperty("user.home");
        }
        return extractRtBootstrapJar(agentFile, resolveSecureCacheDir(rewindHome, home));
    }

    static File extractRtBootstrapJar(File agentFile, Path cacheDir) throws Exception {
        String sha256Hex = sha256Hex(agentFile.toPath());
        Path cachedJar = cacheDir.resolve("rewind-rt-boot-" + sha256Hex + ".jar");
        if (Files.isRegularFile(cachedJar) && Files.size(cachedJar) > 0) {
            return cachedJar.toFile();
        }

        Path tempFile = POSIX_SUPPORTED
                ? Files.createTempFile(cacheDir, "rewind-rt-boot-tmp-", ".jar",
                        PosixFilePermissions.asFileAttribute(FILE_PERMS))
                : Files.createTempFile(cacheDir, "rewind-rt-boot-tmp-", ".jar");
        byte[] buf = new byte[8192];
        try {
            try (JarFile src = new JarFile(agentFile);
                 JarOutputStream out = new JarOutputStream(Files.newOutputStream(tempFile))) {
                Enumeration<JarEntry> entries = src.entries();
                while (entries.hasMoreElements()) {
                    JarEntry entry = entries.nextElement();
                    String name = entry.getName();
                    if (!entry.isDirectory() && name.startsWith("dev/rewind/rt/") && name.endsWith(".class")) {
                        JarEntry outEntry = new JarEntry(name);
                        out.putNextEntry(outEntry);
                        try (InputStream in = src.getInputStream(entry)) {
                            int n;
                            while ((n = in.read(buf)) >= 0) {
                                out.write(buf, 0, n);
                            }
                        }
                        out.closeEntry();
                    }
                }
            }
            if (POSIX_SUPPORTED) {
                try {
                    Files.setPosixFilePermissions(tempFile, FILE_PERMS);
                } catch (UnsupportedOperationException | IOException ignored) {
                }
            }
            try {
                Files.move(
                        tempFile,
                        cachedJar,
                        StandardCopyOption.ATOMIC_MOVE,
                        StandardCopyOption.REPLACE_EXISTING
                );
            } catch (AtomicMoveNotSupportedException ignored) {
                Files.move(tempFile, cachedJar, StandardCopyOption.REPLACE_EXISTING);
            }
        } finally {
            Files.deleteIfExists(tempFile);
        }
        return cachedJar.toFile();
    }

    static Path resolveSecureCacheDir(String rewindHome, String userHome) throws IOException {
        Path preferred = null;
        if (rewindHome != null && !rewindHome.isBlank()) {
            preferred = Paths.get(rewindHome, "cache");
        } else if (userHome != null && !userHome.isBlank()) {
            preferred = Paths.get(userHome, ".rewind", "cache");
        }
        if (preferred != null) {
            try {
                if (POSIX_SUPPORTED) {
                    Files.createDirectories(preferred, PosixFilePermissions.asFileAttribute(DIR_PERMS));
                    Files.setPosixFilePermissions(preferred, DIR_PERMS);
                } else {
                    Files.createDirectories(preferred);
                }
                if (Files.isDirectory(preferred) && Files.isWritable(preferred)) {
                    return preferred;
                }
            } catch (IOException | SecurityException | UnsupportedOperationException ignored) {
                // Fall back to private temporary directory below
            }
        }
        if (POSIX_SUPPORTED) {
            return Files.createTempDirectory("rewind-cache-", PosixFilePermissions.asFileAttribute(DIR_PERMS));
        }
        return Files.createTempDirectory("rewind-cache-");
    }

    static String sha256Hex(Path file) throws Exception {
        MessageDigest md = MessageDigest.getInstance("SHA-256");
        byte[] buf = new byte[8192];
        try (InputStream in = Files.newInputStream(file)) {
            int n;
            while ((n = in.read(buf)) >= 0) {
                if (n > 0) {
                    md.update(buf, 0, n);
                }
            }
        }
        byte[] digest = md.digest();
        StringBuilder sb = new StringBuilder(digest.length * 2);
        for (byte b : digest) {
            sb.append(Character.forDigit((b >>> 4) & 0xF, 16));
            sb.append(Character.forDigit(b & 0xF, 16));
        }
        return sb.toString();
    }
}
