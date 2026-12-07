package dev.rewind.agent;

import java.io.File;
import java.io.InputStream;
import java.lang.instrument.Instrumentation;
import java.net.URI;
import java.nio.file.AtomicMoveNotSupportedException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.nio.file.StandardCopyOption;
import java.util.Enumeration;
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
    private RewindAgent() {}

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

    private static File extractRtBootstrapJar(File agentFile) throws Exception {
        Path tmpDir = Paths.get(System.getProperty("java.io.tmpdir"));
        Path cachedJar = tmpDir.resolve(
                "rewind-rt-boot-" + agentFile.length() + "-" + agentFile.lastModified() + ".jar"
        );
        if (Files.isRegularFile(cachedJar) && Files.size(cachedJar) > 0) {
            return cachedJar.toFile();
        }

        Files.createDirectories(tmpDir);
        Path tempFile = Files.createTempFile(tmpDir, "rewind-rt-boot-tmp-", ".jar");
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
}
