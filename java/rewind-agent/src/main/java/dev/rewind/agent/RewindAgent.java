package dev.rewind.agent;

import java.io.BufferedReader;
import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.io.InputStreamReader;
import java.lang.instrument.Instrumentation;
import java.lang.management.ManagementFactory;
import java.net.URI;
import java.nio.charset.StandardCharsets;
import java.nio.file.AtomicMoveNotSupportedException;
import java.nio.file.FileSystems;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.nio.file.StandardCopyOption;
import java.nio.file.attribute.BasicFileAttributes;
import java.nio.file.attribute.FileTime;
import java.nio.file.attribute.PosixFilePermission;
import java.nio.file.attribute.PosixFilePermissions;
import java.security.MessageDigest;
import java.util.Collections;
import java.util.Enumeration;
import java.util.HashMap;
import java.util.HashSet;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.jar.JarEntry;
import java.util.jar.JarFile;
import java.util.jar.JarOutputStream;
import java.util.regex.Matcher;
import java.util.regex.Pattern;
import java.util.zip.ZipEntry;
import java.util.zip.ZipFile;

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
    private static final Pattern AGENT_ARG_KEY_PATTERN =
            Pattern.compile("(?:^|[;&,])([A-Za-z0-9_.-]+)=");
    private static final String RT_CLASS_LIST_RESOURCE = "META-INF/rewind-rt-classes.txt";
    private static volatile String cachedFingerprint;
    private static volatile String bootstrapConflictCause;
    private static volatile String bootstrapConflictMessage;
    private static volatile Set<String> foreignAgentLocations = Collections.emptySet();
    private static volatile String agentExcludeArg = "";
    private static volatile String agentIncludeArg = "";
    private static volatile String agentModeArg = "";
    private static volatile String agentTierArg = "";
    private static volatile String agentOutArg = "";
    private static volatile String agentEventsOutArg = "";
    private static volatile String agentSketchOutArg = "";
    private static volatile String agentSampleRateArg = "";
    private static volatile String agentWindowSizeArg = "";
    private static volatile String agentJfrArg = "";
    private static volatile String agentSampleIntervalMsArg = "";
    private static volatile String agentClassSummaryArg = "";

    private RewindAgent() {}

    public static String getBootstrapConflictCause() {
        return bootstrapConflictCause;
    }

    public static String getBootstrapConflictMessage() {
        return bootstrapConflictMessage;
    }

    static void setBootstrapConflictForTest(String cause, String message) {
        bootstrapConflictCause = cause;
        bootstrapConflictMessage = message;
    }

    /** Installation outcome of the last premain: "not_installed", "installed" or "disabled". */
    private static volatile String installationState = "not_installed";

    /**
     * Definitive installation state. "disabled" means premain hit a bootstrap or registration conflict
     * and registered no class transformer; {@code rewind.agent.disabled} then carries the cause for code
     * in other class loaders, and {@code RewindScheduler.startSession} refuses to start.
     */
    public static String getInstallationState() {
        return installationState;
    }

    /** Leaves the application untouched and publishes the cause once, on every launch path. */
    private static void disableActivation() {
        installationState = "disabled";
        String cause = bootstrapConflictCause + ": " + bootstrapConflictMessage;
        try {
            // Same key as RewindScheduler.AGENT_DISABLED_PROPERTY; literal so a broken runtime is not loaded.
            System.setProperty("rewind.agent.disabled", cause);
        } catch (Throwable ignored) {
        }
        System.err.println("[rewind-agent] disabled: " + cause
                + "; no classes were instrumented. Make the Rewind cache directory writable"
                + " (REWIND_HOME/cache, ~/.rewind/cache or java.io.tmpdir) and keep dev.rewind.rt off"
                + " -Xbootclasspath and the system class path, then re-run.");
    }

    static Set<String> getForeignAgentLocations() {
        return foreignAgentLocations;
    }

    static String getAgentExcludeArg() {
        return agentExcludeArg;
    }

    static String getAgentIncludeArg() {
        return agentIncludeArg;
    }

    static String getAgentClassSummaryArg() {
        return agentClassSummaryArg;
    }

    private static void recordBootstrapConflict(String cause, String message) {
        if (bootstrapConflictCause == null) {
            bootstrapConflictCause = cause;
            bootstrapConflictMessage = message;
        }
    }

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
                        return fingerprintForAgentFile(agentFile);
                    }
                }
            }
        } catch (Throwable ignored) {
            // Fall back cleanly when running unpacked or from a non-file code source.
        }
        return "dev-v1";
    }

    /** Full SHA-256 hex of the agent jar; shares the per-JVM digest memo with the boot-jar extraction. */
    static String fingerprintForAgentFile(File agentFile) throws Exception {
        return agentJarSha256(agentFile.toPath(), null, System.currentTimeMillis());
    }

    public static void premain(String agentArgs, Instrumentation inst) {
        final boolean timing = isAgentTimingEnabled();
        final long tStart = timing ? System.nanoTime() : 0L;
        bootstrapConflictCause = null;
        bootstrapConflictMessage = null;
        parseAgentArgs(agentArgs);

        File agentFile = null;
        Set<String> selfLocations = new HashSet<>();
        try {
            java.security.CodeSource cs = RewindAgent.class.getProtectionDomain().getCodeSource();
            if (cs != null && cs.getLocation() != null) {
                URI location = cs.getLocation().toURI();
                if ("file".equalsIgnoreCase(location.getScheme())) {
                    File f = new File(location);
                    addCanonicalPathAndUri(f.toPath(), selfLocations);
                    if (f.isFile()) {
                        agentFile = f;
                    }
                }
            }
        } catch (Throwable ignored) {
        }

        String profileProp = firstNonBlank(System.getProperty("rewind.profile"), System.getenv("REWIND_PROFILE"));
        String mode = firstNonBlank(agentModeArg, System.getProperty("rewind.mode"), System.getenv("REWIND_MODE"));
        String tier = firstNonBlank(agentTierArg, System.getProperty("rewind.tier"), System.getenv("REWIND_TIER"));
        boolean isProfileMode = "profile".equalsIgnoreCase(mode)
                || "profile-sketch".equalsIgnoreCase(mode)
                || (isBlank(mode) && !isBlank(profileProp) && !"off".equalsIgnoreCase(profileProp));
        if (isProfileMode) {
            if ("off".equalsIgnoreCase(profileProp)) {
                return;
            }
            boolean isTier2 = "profile-sketch".equalsIgnoreCase(mode)
                    || "tier2".equalsIgnoreCase(tier)
                    || "tier2".equalsIgnoreCase(profileProp);
            if (isTier2) {
                foreignAgentLocations = collectForeignAgentLocations(selfLocations);
                startTier2Profile(agentFile, inst);
            } else {
                startTier1Profile();
            }
            return;
        }

        final long tArgs = timing ? System.nanoTime() : 0L;
        foreignAgentLocations = collectForeignAgentLocations(selfLocations);
        final long tForeign = timing ? System.nanoTime() : 0L;

        File bootJar = null;
        if (agentFile != null) {
            try {
                File extracted = extractRtBootstrapJar(agentFile);
                inst.appendToBootstrapClassLoaderSearch(new JarFile(extracted));
                bootJar = extracted;
            } catch (Throwable t) {
                recordBootstrapConflict(
                        "bootstrap_classload_error",
                        "Failed to append rt bootstrap jar: " + t
                );
                System.err.println("[rewind-agent] Warning: failed to append rt bootstrap jar: " + t);
            }
        }

        final long tBootJar = timing ? System.nanoTime() : 0L;
        preloadRuntimeClasses(agentFile, bootJar);
        final long tPreload = timing ? System.nanoTime() : 0L;

        // Transactional install: transformed classes call dev.rewind.rt, so never rewrite anything
        // unless the runtime is the single bootstrap copy every loader resolves.
        if (bootstrapConflictCause != null) {
            disableActivation();
            return;
        }
        try {
            RewindClassTransformer transformer = new RewindClassTransformer(
                    foreignAgentLocations, agentExcludeArg, agentIncludeArg);
            transformer.warmUp();
            inst.addTransformer(RewindJava9ModuleSupport.wrapTransformer(transformer, inst), false);
            installationState = "installed";
        } catch (Throwable t) {
            recordBootstrapConflict(
                    "agent_conflict",
                    "Failed to initialize or register RewindClassTransformer: " + t
            );
            disableActivation();
            return;
        }
        try {
            dev.rewind.rt.RewindAutoSession.installReportOnExitIfRequested();
        } catch (Throwable t) {
            System.err.println("[rewind-agent] Warning: failed to install session report: " + t);
        }
        if (timing) {
            long tEnd = System.nanoTime();
            System.err.println("[rewind-agent] premain timing: total=" + fmtMs(tEnd - tStart)
                    + " args=" + fmtMs(tArgs - tStart)
                    + " foreignAgents=" + fmtMs(tForeign - tArgs)
                    + " bootJar=" + fmtMs(tBootJar - tForeign)
                    + " preload=" + fmtMs(tPreload - tBootJar)
                    + " transformer=" + fmtMs(tEnd - tPreload));
        }
    }

    /** Opt-in premain phase timing: -Drewind.agent.timing=true or REWIND_AGENT_TIMING=1|true. */
    static boolean isAgentTimingEnabled() {
        try {
            if ("true".equalsIgnoreCase(System.getProperty("rewind.agent.timing"))) {
                return true;
            }
            String env = System.getenv("REWIND_AGENT_TIMING");
            return env != null && ("1".equals(env.trim()) || "true".equalsIgnoreCase(env.trim()));
        } catch (Throwable ignored) {
            return false;
        }
    }

    static String fmtMs(long nanos) {
        long tenths = Math.max(0L, nanos) / 100_000L;
        return (tenths / 10) + "." + (tenths % 10) + "ms";
    }

    private static void startTier1Profile() {
        try {
            String eventsOutRaw = firstNonBlank(
                    agentEventsOutArg,
                    System.getProperty("rewind.eventsOut"),
                    System.getProperty("rewind.profile.eventsOut"),
                    System.getenv("REWIND_EVENTS_OUT"),
                    agentOutArg,
                    System.getProperty("rewind.out"),
                    System.getenv("REWIND_OUT")
            );
            Path eventsOut = !isBlank(eventsOutRaw)
                    ? Paths.get(eventsOutRaw)
                    : Paths.get(".rewind", "tier1-events.json");
            String jfrMode = firstNonBlank(
                    agentJfrArg,
                    System.getProperty("rewind.profile.jfr"),
                    System.getenv("REWIND_PROFILE_JFR")
            );
            long sampleIntervalMs = parsePositiveLong(
                    firstNonBlank(
                            agentSampleIntervalMsArg,
                            System.getProperty("rewind.profile.sampleIntervalMs"),
                            System.getenv("REWIND_PROFILE_SAMPLE_INTERVAL_MS")
                    ),
                    250L
            );
            dev.rewind.rt.RewindProfileRecorder.configure(eventsOut, jfrMode, sampleIntervalMs);
            dev.rewind.rt.RewindProfileRecorder.start();
            String capsuleOutRaw = resolveCapsuleV2OutRaw();
            if (!isBlank(capsuleOutRaw)) {
                dev.rewind.rt.RewindCapsuleV2Recorder.configure(Paths.get(capsuleOutRaw));
            }
        } catch (Throwable ignored) {
            // Tier 1 profiler must never fail user code or JVM startup.
        }
    }

    private static String resolveCapsuleV2OutRaw() {
        return firstNonBlank(
                System.getProperty("rewind.capsuleV2Out"),
                System.getProperty("rewind.capsuleOut"),
                System.getenv("REWIND_CAPSULE_V2_OUT"),
                System.getenv("REWIND_CAPSULE_OUT")
        );
    }

    private static void startTier2Profile(File agentFile, Instrumentation inst) {
        String eventsOutRaw = firstNonBlank(
                agentEventsOutArg,
                System.getProperty("rewind.eventsOut"),
                System.getProperty("rewind.profile.eventsOut"),
                System.getenv("REWIND_EVENTS_OUT")
        );
        boolean hasEventsOut = !isBlank(eventsOutRaw);
        String capsuleOutRaw = resolveCapsuleV2OutRaw();
        boolean hasCapsuleOut = !isBlank(capsuleOutRaw);

        File bootJar = null;
        if (agentFile != null) {
            try {
                File extracted = extractProfileRtBootstrapJar(agentFile);
                inst.appendToBootstrapClassLoaderSearch(new JarFile(extracted));
                bootJar = extracted;
            } catch (Throwable t) {
                recordBootstrapConflict(
                        "bootstrap_classload_error",
                        "Failed to append profile rt bootstrap jar: " + t
                );
                System.err.println("[rewind-agent] Warning: failed to append profile rt bootstrap jar: " + t);
            }
        }

        ClassLoader targetLoader = bootJar != null ? null : RewindAgent.class.getClassLoader();
        try {
            Class.forName("dev.rewind.rt.RewindSyncSketchRecorder", true, targetLoader);
            if (hasEventsOut) {
                Class.forName("dev.rewind.rt.RewindProfileRecorder", true, targetLoader);
            }
            if (hasCapsuleOut) {
                Class.forName("dev.rewind.rt.RewindCapsuleV2Recorder", true, targetLoader);
            }
        } catch (Throwable t) {
            recordBootstrapConflict(
                    "bootstrap_classload_error",
                    "Failed to preload profile runtime classes: " + t
            );
        }

        if (bootstrapConflictCause != null || (agentFile != null && bootJar == null)) {
            if (bootstrapConflictCause == null) {
                recordBootstrapConflict(
                        "bootstrap_classload_error",
                        "Profile runtime bootstrap jar was not installed"
                );
            }
            disableActivation();
            return;
        }

        try {
            String sketchOutRaw = firstNonBlank(
                    agentSketchOutArg,
                    System.getProperty("rewind.sketchOut"),
                    System.getProperty("rewind.profile.sketchOut"),
                    System.getenv("REWIND_SKETCH_OUT"),
                    agentOutArg,
                    System.getProperty("rewind.out"),
                    System.getenv("REWIND_OUT")
            );
            Path sketchOut = !isBlank(sketchOutRaw)
                    ? Paths.get(sketchOutRaw)
                    : Paths.get(".rewind", "tier2-sketch.json");
            int sampleRate = (int) parsePositiveLong(
                    firstNonBlank(
                            agentSampleRateArg,
                            System.getProperty("rewind.sketchSampleRate"),
                            System.getenv("REWIND_SKETCH_SAMPLE_RATE")
                    ),
                    1L
            );
            int windowSize = (int) parsePositiveLong(
                    firstNonBlank(
                            agentWindowSizeArg,
                            System.getProperty("rewind.sketchWindowSize"),
                            System.getenv("REWIND_SKETCH_WINDOW_SIZE")
                    ),
                    64L
            );
            dev.rewind.rt.RewindSyncSketchRecorder.configure(sketchOut, sampleRate, windowSize);
            dev.rewind.rt.RewindSyncSketchRecorder.start();

            if (hasEventsOut) {
                String jfrMode = firstNonBlank(
                        agentJfrArg,
                        System.getProperty("rewind.profile.jfr"),
                        System.getenv("REWIND_PROFILE_JFR")
                );
                long sampleIntervalMs = parsePositiveLong(
                        firstNonBlank(
                                agentSampleIntervalMsArg,
                                System.getProperty("rewind.profile.sampleIntervalMs"),
                                System.getenv("REWIND_PROFILE_SAMPLE_INTERVAL_MS")
                        ),
                        250L
                );
                dev.rewind.rt.RewindProfileRecorder.configure(Paths.get(eventsOutRaw), jfrMode, sampleIntervalMs);
                dev.rewind.rt.RewindProfileRecorder.start();
            }

            if (hasCapsuleOut) {
                dev.rewind.rt.RewindCapsuleV2Recorder.configure(Paths.get(capsuleOutRaw));
            }

            RewindSyncSketchTransformer transformer = new RewindSyncSketchTransformer(
                    foreignAgentLocations, agentExcludeArg, agentIncludeArg);
            transformer.warmUp();
            inst.addTransformer(RewindJava9ModuleSupport.wrapTransformer(transformer, inst), false);
        } catch (Throwable t) {
            recordBootstrapConflict(
                    "agent_conflict",
                    "Failed to initialize Tier 2 sync sketch profiler: " + t
            );
            System.err.println("[rewind-agent] Warning: failed to initialize Tier 2 profiler: " + t);
        }
    }

    private static void parseAgentArgs(String agentArgs) {
        agentExcludeArg = "";
        agentIncludeArg = "";
        agentModeArg = "";
        agentTierArg = "";
        agentOutArg = "";
        agentEventsOutArg = "";
        agentSketchOutArg = "";
        agentSampleRateArg = "";
        agentWindowSizeArg = "";
        agentJfrArg = "";
        agentSampleIntervalMsArg = "";
        agentClassSummaryArg = "";
        if (isBlank(agentArgs)) {
            return;
        }
        StringBuilder excludeBuf = new StringBuilder();
        StringBuilder includeBuf = new StringBuilder();
        Matcher m = AGENT_ARG_KEY_PATTERN.matcher(agentArgs);
        String currentKey = null;
        int valueStart = -1;
        while (m.find()) {
            if (currentKey != null) {
                appendAgentArgValue(currentKey, agentArgs.substring(valueStart, m.start()), excludeBuf, includeBuf);
            }
            currentKey = m.group(1);
            valueStart = m.end();
        }
        if (currentKey != null) {
            appendAgentArgValue(currentKey, agentArgs.substring(valueStart), excludeBuf, includeBuf);
        }
        agentExcludeArg = excludeBuf.toString();
        agentIncludeArg = includeBuf.toString();
    }

    private static void appendAgentArgValue(
            String key, String rawVal, StringBuilder excludeBuf, StringBuilder includeBuf) {
        String val = rawVal == null ? "" : rawVal.trim();
        if (val.isEmpty()) {
            return;
        }
        if ("exclude".equals(key) || "rewind.exclude".equals(key)) {
            if (excludeBuf.length() > 0) {
                excludeBuf.append(',');
            }
            excludeBuf.append(val);
        } else if ("include".equals(key) || "rewind.include".equals(key)) {
            if (includeBuf.length() > 0) {
                includeBuf.append(',');
            }
            includeBuf.append(val);
        } else if ("mode".equals(key) || "rewind.mode".equals(key)) {
            agentModeArg = val;
        } else if ("tier".equals(key) || "rewind.tier".equals(key)) {
            agentTierArg = val;
        } else if ("out".equals(key) || "rewind.out".equals(key)) {
            agentOutArg = val;
        } else if ("eventsOut".equals(key) || "rewind.eventsOut".equals(key)) {
            agentEventsOutArg = val;
        } else if ("sketchOut".equals(key) || "rewind.sketchOut".equals(key)) {
            agentSketchOutArg = val;
        } else if ("sampleRate".equals(key) || "rewind.sketchSampleRate".equals(key)) {
            agentSampleRateArg = val;
        } else if ("windowSize".equals(key) || "rewind.sketchWindowSize".equals(key)) {
            agentWindowSizeArg = val;
        } else if ("jfr".equals(key) || "rewind.profile.jfr".equals(key)) {
            agentJfrArg = val;
        } else if ("sampleIntervalMs".equals(key) || "rewind.profile.sampleIntervalMs".equals(key)) {
            agentSampleIntervalMsArg = val;
        } else if ("classSummaryFile".equals(key) || "rewind.classSummaryFile".equals(key)) {
            agentClassSummaryArg = val;
        }
    }

    private static String firstNonBlank(String... candidates) {
        if (candidates == null) {
            return null;
        }
        for (String c : candidates) {
            if (!isBlank(c)) {
                return c.trim();
            }
        }
        return null;
    }

    private static long parsePositiveLong(String raw, long defaultVal) {
        if (isBlank(raw)) {
            return defaultVal;
        }
        try {
            long v = Long.parseLong(raw.trim());
            return v > 0L ? v : defaultVal;
        } catch (NumberFormatException ignored) {
            return defaultVal;
        }
    }

    private static Path normalizePath(Path p) {
        try {
            return p.toRealPath().normalize();
        } catch (Throwable ignored) {
            return p.toAbsolutePath().normalize();
        }
    }

    private static void addCanonicalPathAndUri(Path p, Set<String> out) {
        Path norm = normalizePath(p);
        out.add(norm.toString());
        out.add(norm.toUri().toString());
    }

    private static Set<String> collectForeignAgentLocations(Set<String> selfLocations) {
        Set<String> foreign = new HashSet<>();
        try {
            List<String> inputArgs = ManagementFactory.getRuntimeMXBean().getInputArguments();
            for (String arg : inputArgs) {
                if (arg == null || !arg.startsWith("-javaagent:")) {
                    continue;
                }
                String spec = arg.substring("-javaagent:".length());
                if (spec.isEmpty()) {
                    continue;
                }
                File candidate = new File(spec);
                if (!candidate.exists()) {
                    int eq = spec.indexOf('=');
                    if (eq > 0) {
                        spec = spec.substring(0, eq);
                    } else if (eq == 0) {
                        continue;
                    }
                }
                Path norm = normalizePath(Paths.get(spec));
                String normStr = norm.toString();
                String normUri = norm.toUri().toString();
                if (!selfLocations.contains(normStr) && !selfLocations.contains(normUri)) {
                    foreign.add(normStr);
                    foreign.add(normUri);
                }
            }
        } catch (Throwable ignored) {
        }
        return foreign.isEmpty() ? Collections.<String>emptySet() : Collections.unmodifiableSet(foreign);
    }

    private static void preloadJdkLockClasses() {
        String[] lockClasses = {
                "java.util.concurrent.locks.AbstractOwnableSynchronizer",
                "java.util.concurrent.locks.AbstractQueuedSynchronizer",
                "java.util.concurrent.locks.AbstractQueuedLongSynchronizer",
                "java.util.concurrent.locks.LockSupport",
                "java.util.concurrent.locks.ReentrantLock"
        };
        for (String name : lockClasses) {
            try {
                Class.forName(name, true, null);
            } catch (Throwable ignored) {
            }
        }
    }

    private static void preloadRuntimeClasses(File agentFile, File bootJar) {
        preloadJdkLockClasses();
        if (bootJar != null) {
            try {
                Class<?> hooksCls = Class.forName(
                        "dev.rewind.rt.RewindHooks", false, RewindAgent.class.getClassLoader());
                if (hooksCls.getClassLoader() != null) {
                    recordBootstrapConflict(
                            "agent_conflict",
                            "dev.rewind.rt.RewindHooks was loaded by non-bootstrap classloader: "
                                    + hooksCls.getClassLoader()
                    );
                    System.err.println("[rewind-agent] Warning: RewindHooks loaded by non-bootstrap classloader: "
                            + hooksCls.getClassLoader());
                }
            } catch (Throwable t) {
                recordBootstrapConflict(
                        "bootstrap_classload_error",
                        "Failed to resolve dev.rewind.rt.RewindHooks on bootstrap classloader: " + t
                );
                System.err.println("[rewind-agent] Warning: failed to resolve RewindHooks: " + t);
            }
        }

        Set<String> bootEntries = null;
        if (bootJar != null) {
            bootEntries = new HashSet<>();
            try (JarFile jf = new JarFile(bootJar)) {
                Enumeration<JarEntry> entries = jf.entries();
                while (entries.hasMoreElements()) {
                    JarEntry je = entries.nextElement();
                    if (!je.isDirectory() && je.getName().endsWith(".class")) {
                        bootEntries.add(je.getName());
                    }
                }
            } catch (Throwable t) {
                recordBootstrapConflict(
                        "bootstrap_classload_error",
                        "Failed to read rt bootstrap jar entries: " + t
                );
                System.err.println("[rewind-agent] Warning: failed to read rt bootstrap jar entries: " + t);
                return;
            }
        }

        ClassLoader agentLoader = RewindAgent.class.getClassLoader();
        ClassLoader targetLoader = bootJar != null ? null : agentLoader;
        try (InputStream in = agentLoader.getResourceAsStream(RT_CLASS_LIST_RESOURCE)) {
            if (in == null) {
                if (agentFile != null && agentFile.isFile()) {
                    recordBootstrapConflict(
                            "bootstrap_classload_error",
                            "Missing " + RT_CLASS_LIST_RESOURCE + " in agent jar " + agentFile
                    );
                    System.err.println("[rewind-agent] Warning: missing " + RT_CLASS_LIST_RESOURCE);
                }
                return;
            }
            try (BufferedReader reader = new BufferedReader(new InputStreamReader(in, StandardCharsets.UTF_8))) {
                String line;
                while ((line = reader.readLine()) != null) {
                    String name = line.trim();
                    if (name.isEmpty()) {
                        continue;
                    }
                    if (bootEntries != null) {
                        String entryName = name.replace('.', '/') + ".class";
                        if (!bootEntries.contains(entryName)) {
                            continue;
                        }
                    }
                    try {
                        Class.forName(name, true, targetLoader);
                    } catch (Throwable t) {
                        if (bootJar != null || t instanceof LinkageError) {
                            recordBootstrapConflict(
                                    "bootstrap_classload_error",
                                    "Failed to preload " + name + ": " + t
                            );
                            System.err.println("[rewind-agent] Warning: failed to preload " + name + ": " + t);
                        }
                    }
                }
            }
        } catch (Throwable t) {
            if (agentFile != null && agentFile.isFile()) {
                recordBootstrapConflict(
                        "bootstrap_classload_error",
                        "Failed to read " + RT_CLASS_LIST_RESOURCE + ": " + t
                );
            }
            System.err.println("[rewind-agent] Warning: failed reading " + RT_CLASS_LIST_RESOURCE + ": " + t);
        }
    }

    static File extractRtBootstrapJar(File agentFile) throws Exception {
        String rewindHome = System.getenv("REWIND_HOME");
        String home = System.getenv("HOME");
        if (isBlank(home)) {
            home = System.getProperty("user.home");
        }
        Path baseCacheDir = resolveSecureCacheDir(rewindHome, home);
        return extractRtBootstrapJar(agentFile, resolveVersionedCacheDir(baseCacheDir));
    }

    private static final String[] PROFILE_RT_FIXED_ENTRIES = {
            "dev/rewind/rt/RewindProfileRecorder.class",
            "dev/rewind/rt/RewindProfileRecorder$EventEntry.class",
            "dev/rewind/rt/RewindProfileRecorder$ExceptionEntry.class",
            "dev/rewind/rt/RewindProfileRecorder$SampledThreadEntry.class",
            "dev/rewind/rt/RewindSyncSketchRecorder.class",
            "dev/rewind/rt/RewindSyncSketchRecorder$HeldLock.class",
            "dev/rewind/rt/RewindSyncSketchRecorder$MaterializedEvent.class",
            "dev/rewind/rt/RewindSyncSketchRecorder$OrderingEdge.class",
            "dev/rewind/rt/RewindSyncSketchRecorder$ThreadRing.class",
            "dev/rewind/rt/RewindCapsuleV2Recorder.class"
    };

    private static final String[] PROFILE_RT_ANON_PREFIXES = {
            "dev/rewind/rt/RewindProfileRecorder$",
            "dev/rewind/rt/RewindSyncSketchRecorder$",
            "dev/rewind/rt/RewindCapsuleV2Recorder$"
    };

    private static boolean isProfileRtEntry(String normalizedName) {
        for (String fixed : PROFILE_RT_FIXED_ENTRIES) {
            if (fixed.equals(normalizedName)) {
                return true;
            }
        }
        for (String nestedPrefix : PROFILE_RT_ANON_PREFIXES) {
            if (normalizedName.startsWith(nestedPrefix)) {
                return true;
            }
        }
        return false;
    }

    static File extractProfileRtBootstrapJar(File agentFile) throws Exception {
        String rewindHome = System.getenv("REWIND_HOME");
        String home = System.getenv("HOME");
        if (isBlank(home)) {
            home = System.getProperty("user.home");
        }
        Path baseCacheDir = resolveSecureCacheDir(rewindHome, home);
        return extractProfileRtBootstrapJar(agentFile, resolveVersionedCacheDir(baseCacheDir));
    }

    static File extractProfileRtBootstrapJar(File agentFile, Path cacheDir) throws Exception {
        Path agentPath = agentFile.toPath();
        // A1:SK-06: content-addressed (size + mtime could reuse a jar extracted from different agent bytes).
        String cacheKey = sha256Hex(agentPath);
        String prefix = "rewind-profile-rt-boot-";
        Path cachedJar = cacheDir.resolve(prefix + cacheKey + ".jar");
        if (Files.isRegularFile(cachedJar) && Files.size(cachedJar) > 0) {
            return cachedJar.toFile();
        }

        int runtimeVersion = getRuntimeJavaFeatureVersion();
        Path tempFile = createTempBootJar(cacheDir, prefix);
        byte[] buf = new byte[8192];
        try {
            try (ZipFile src = new ZipFile(agentFile);
                 JarOutputStream out = new JarOutputStream(Files.newOutputStream(tempFile))) {
                // A1:SK-06: include fixed profile entries plus every nested class (anonymous or named,
                // any numbering), selecting the highest MRJAR version <= runtimeVersion per entry.
                Map<String, ZipEntry> selectedEntries = new LinkedHashMap<String, ZipEntry>();
                Map<String, Integer> selectedVersions = new HashMap<String, Integer>();
                Enumeration<? extends ZipEntry> all = src.entries();
                while (all.hasMoreElements()) {
                    ZipEntry entry = all.nextElement();
                    if (entry.isDirectory()) {
                        continue;
                    }
                    String name = entry.getName();
                    if (!name.endsWith(".class")) {
                        continue;
                    }
                    String normalized = null;
                    int ver = -1;
                    if (name.startsWith("dev/rewind/rt/")) {
                        normalized = name;
                        ver = 8;
                    } else if (name.startsWith("META-INF/versions/")) {
                        int verStart = "META-INF/versions/".length();
                        int slash = name.indexOf('/', verStart);
                        if (slash > verStart) {
                            try {
                                int parsed = Integer.parseInt(name.substring(verStart, slash));
                                if (parsed >= 9 && parsed <= runtimeVersion) {
                                    normalized = name.substring(slash + 1);
                                    ver = parsed;
                                }
                            } catch (NumberFormatException ignored) {
                            }
                        }
                    }
                    if (normalized != null && isProfileRtEntry(normalized)) {
                        Integer curVer = selectedVersions.get(normalized);
                        if (curVer == null || ver > curVer.intValue()) {
                            selectedEntries.put(normalized, entry);
                            selectedVersions.put(normalized, Integer.valueOf(ver));
                        }
                    }
                }
                for (Map.Entry<String, ZipEntry> sel : selectedEntries.entrySet()) {
                    copyBootEntry(src, sel.getValue(), sel.getKey(), out, buf);
                }
            }
            finalizeTempBootJar(tempFile, cachedJar);
        } finally {
            Files.deleteIfExists(tempFile);
        }
        return cachedJar.toFile();
    }

    static File extractRtBootstrapJar(File agentFile, Path cacheDir) throws Exception {
        String sha256Hex = agentJarSha256(agentFile.toPath(), cacheDir, System.currentTimeMillis());
        String prefix = "rewind-rt-boot-";
        Path cachedJar = cacheDir.resolve(prefix + sha256Hex + ".jar");
        if (Files.isRegularFile(cachedJar) && Files.size(cachedJar) > 0) {
            return cachedJar.toFile();
        }

        int runtimeVersion = getRuntimeJavaFeatureVersion();
        Path tempFile = createTempBootJar(cacheDir, prefix);
        byte[] buf = new byte[8192];
        try {
            try (JarFile src = new JarFile(agentFile);
                 JarOutputStream out = new JarOutputStream(Files.newOutputStream(tempFile))) {
                Map<String, JarEntry> selectedEntries = new LinkedHashMap<>();
                Map<String, Integer> selectedVersions = new HashMap<>();
                Enumeration<JarEntry> entries = src.entries();
                while (entries.hasMoreElements()) {
                    JarEntry entry = entries.nextElement();
                    if (entry.isDirectory()) {
                        continue;
                    }
                    String name = entry.getName();
                    if (!name.endsWith(".class")) {
                        continue;
                    }
                    if (name.startsWith("dev/rewind/rt/")) {
                        Integer curVer = selectedVersions.get(name);
                        if (curVer == null || 8 > curVer) {
                            selectedEntries.put(name, entry);
                            selectedVersions.put(name, 8);
                        }
                    } else if (name.startsWith("META-INF/versions/")) {
                        int verStart = "META-INF/versions/".length();
                        int slash = name.indexOf('/', verStart);
                        if (slash > verStart) {
                            int ver;
                            try {
                                ver = Integer.parseInt(name.substring(verStart, slash));
                            } catch (NumberFormatException ignored) {
                                continue;
                            }
                            if (ver >= 9 && ver <= runtimeVersion) {
                                String normalized = name.substring(slash + 1);
                                if (normalized.startsWith("dev/rewind/rt/")) {
                                    Integer curVer = selectedVersions.get(normalized);
                                    if (curVer == null || ver > curVer) {
                                        selectedEntries.put(normalized, entry);
                                        selectedVersions.put(normalized, ver);
                                    }
                                }
                            }
                        }
                    }
                }
                for (Map.Entry<String, JarEntry> sel : selectedEntries.entrySet()) {
                    copyBootEntry(src, sel.getValue(), sel.getKey(), out, buf);
                }
            }
            finalizeTempBootJar(tempFile, cachedJar);
        } finally {
            Files.deleteIfExists(tempFile);
        }
        return cachedJar.toFile();
    }

    private static Path createTempBootJar(Path cacheDir, String prefix) throws IOException {
        return POSIX_SUPPORTED
                ? Files.createTempFile(cacheDir, prefix + "tmp-", ".jar",
                        PosixFilePermissions.asFileAttribute(FILE_PERMS))
                : Files.createTempFile(cacheDir, prefix + "tmp-", ".jar");
    }

    private static void copyBootEntry(
            ZipFile src,
            ZipEntry entry,
            String entryName,
            JarOutputStream out,
            byte[] buf
    ) throws IOException {
        out.putNextEntry(new JarEntry(entryName));
        try (InputStream in = src.getInputStream(entry)) {
            int n;
            while ((n = in.read(buf)) >= 0) {
                out.write(buf, 0, n);
            }
        }
        out.closeEntry();
    }

    private static void finalizeTempBootJar(Path tempFile, Path cachedJar) throws IOException {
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
    }

    static int getRuntimeJavaFeatureVersion() {
        String spec = System.getProperty("java.specification.version");
        if (isBlank(spec)) {
            return 8;
        }
        String trimmed = spec.trim();
        if (trimmed.startsWith("1.")) {
            trimmed = trimmed.substring(2);
        }
        int dot = trimmed.indexOf('.');
        if (dot >= 0) {
            trimmed = trimmed.substring(0, dot);
        }
        try {
            int parsed = Integer.parseInt(trimmed);
            return parsed > 0 ? parsed : 8;
        } catch (NumberFormatException ignored) {
            return 8;
        }
    }

    static Path resolveVersionedCacheDir(Path baseCacheDir) throws IOException {
        Path versioned = baseCacheDir.resolve("j" + getRuntimeJavaFeatureVersion());
        if (POSIX_SUPPORTED) {
            Files.createDirectories(versioned, PosixFilePermissions.asFileAttribute(DIR_PERMS));
            try {
                Files.setPosixFilePermissions(versioned, DIR_PERMS);
            } catch (UnsupportedOperationException | IOException ignored) {
            }
        } else {
            Files.createDirectories(versioned);
        }
        return versioned;
    }

    private static boolean isBlank(String s) {
        if (s == null || s.isEmpty()) {
            return true;
        }
        for (int i = 0; i < s.length(); i++) {
            if (!Character.isWhitespace(s.charAt(i))) {
                return false;
            }
        }
        return true;
    }

    static Path resolveSecureCacheDir(String rewindHome, String userHome) throws IOException {
        Path preferred = null;
        if (!isBlank(rewindHome)) {
            preferred = Paths.get(rewindHome, "cache");
        } else if (!isBlank(userHome)) {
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

    // ---- Agent jar SHA-256: per-JVM memo + persistent stat-keyed sidecar (F-PERF-04) ----
    // Hashing the ~1.4 MB agent jar costs ~30 ms / 0.3 G instructions in a fresh JVM (no SHA
    // intrinsic at C1). premain needs the digest twice (boot jar name + transformer fingerprint), so
    // it is memoized per JVM, and persisted next to the boot jar keyed by the jar's stat identity so
    // later JVMs skip the hash entirely. A sidecar is trusted only when the jar's mtime and ctime are
    // both at least DIGEST_RACY_GUARD_MILLIS older than the time the digest was recorded (git's
    // racy-clean rule), so a jar rewritten in place within timestamp granularity is always re-hashed.
    private static final String DIGEST_SIDECAR_TAG = "rewind-agent-digest-v1";
    static final long DIGEST_RACY_GUARD_MILLIS = 2000L;
    static final java.util.concurrent.atomic.AtomicInteger AGENT_JAR_FULL_HASHES =
            new java.util.concurrent.atomic.AtomicInteger();
    private static final Object DIGEST_MEMO_LOCK = new Object();
    private static String digestMemoKey;
    private static String digestMemoSha;

    static final class AgentJarStat {
        final String identity;
        final long mtimeMillis;
        final long ctimeMillis;
        final boolean hasCtime;
        final boolean persistable;

        AgentJarStat(String identity, long mtimeMillis, long ctimeMillis, boolean hasCtime, boolean persistable) {
            this.identity = identity;
            this.mtimeMillis = mtimeMillis;
            this.ctimeMillis = ctimeMillis;
            this.hasCtime = hasCtime;
            this.persistable = persistable;
        }
    }

    /** One stat call where the platform allows: size, mtime, ctime, fileKey (dev/inode). */
    static AgentJarStat statAgentJar(Path jar) throws IOException {
        Object size;
        Object mtime;
        Object ctime = null;
        Object key;
        try {
            Map<String, Object> a = Files.readAttributes(jar, "unix:size,lastModifiedTime,ctime,fileKey");
            size = a.get("size");
            mtime = a.get("lastModifiedTime");
            ctime = a.get("ctime");
            key = a.get("fileKey");
        } catch (UnsupportedOperationException | IllegalArgumentException notUnix) {
            BasicFileAttributes b = Files.readAttributes(jar, BasicFileAttributes.class);
            size = b.size();
            mtime = b.lastModifiedTime();
            key = b.fileKey();
        }
        if (!(size instanceof Long) || !(mtime instanceof FileTime)) {
            return null;
        }
        FileTime m = (FileTime) mtime;
        FileTime c = ctime instanceof FileTime ? (FileTime) ctime : null;
        String identity = "size=" + size + ";mtime=" + m + ";ctime=" + (c == null ? "-" : c.toString())
                + ";key=" + (key == null ? "-" : key.toString());
        return new AgentJarStat(identity, m.toMillis(), c == null ? 0L : c.toMillis(), c != null,
                key != null || c != null);
    }

    static boolean isOutsideRacyWindow(AgentJarStat st, long recordedMillis) {
        long limit = recordedMillis - DIGEST_RACY_GUARD_MILLIS;
        return st.mtimeMillis <= limit && (!st.hasCtime || st.ctimeMillis <= limit);
    }

    static Path digestSidecarPath(Path cacheDir, Path absJar) {
        long h = 0xcbf29ce484222325L;
        String s = absJar.toString();
        for (int i = 0; i < s.length(); i++) {
            h ^= s.charAt(i);
            h *= 0x100000001b3L;
        }
        String hex = Long.toHexString(h);
        while (hex.length() < 16) {
            hex = "0" + hex;
        }
        return cacheDir.resolve("agent-digest-" + hex + ".txt");
    }

    static void clearAgentJarDigestMemoForTest() {
        synchronized (DIGEST_MEMO_LOCK) {
            digestMemoKey = null;
            digestMemoSha = null;
        }
    }

    /**
     * SHA-256 hex of the agent jar, computed at most once per JVM per (path, stat identity), and
     * not at all when a trusted sidecar in {@code cacheDir} (nullable) matches. Returns exactly
     * {@link #sha256Hex(Path)} of the jar.
     */
    static String agentJarSha256(Path jar, Path cacheDir, long nowMillis) throws Exception {
        Path abs = jar.toAbsolutePath();
        AgentJarStat st = null;
        try {
            st = statAgentJar(abs);
        } catch (Throwable ignored) {
        }
        String memoKey = st == null ? null : abs + "\n" + st.identity;
        if (memoKey != null) {
            synchronized (DIGEST_MEMO_LOCK) {
                if (memoKey.equals(digestMemoKey)) {
                    return digestMemoSha;
                }
            }
        }
        Path sidecar = null;
        if (st != null && st.persistable && cacheDir != null) {
            try {
                String s = abs.toString();
                if (s.indexOf('\n') < 0 && s.indexOf('\r') < 0) {
                    sidecar = digestSidecarPath(cacheDir, abs);
                    String cached = readDigestSidecar(sidecar, abs, st);
                    if (cached != null) {
                        rememberAgentJarDigest(memoKey, cached);
                        return cached;
                    }
                }
            } catch (Throwable ignored) {
                // Missing, unreadable or corrupt sidecar: fall back to hashing.
            }
        }
        AGENT_JAR_FULL_HASHES.incrementAndGet();
        String sha = sha256Hex(abs);
        if (st != null) {
            AgentJarStat after = null;
            try {
                after = statAgentJar(abs);
            } catch (Throwable ignored) {
            }
            if (after != null && after.identity.equals(st.identity)) {
                rememberAgentJarDigest(memoKey, sha);
                if (sidecar != null && isOutsideRacyWindow(st, nowMillis)) {
                    try {
                        writeDigestSidecar(sidecar, abs, st, nowMillis, sha);
                    } catch (Throwable ignored) {
                    }
                }
            }
        }
        return sha;
    }

    private static void rememberAgentJarDigest(String memoKey, String sha) {
        synchronized (DIGEST_MEMO_LOCK) {
            digestMemoKey = memoKey;
            digestMemoSha = sha;
        }
    }

    private static String readDigestSidecar(Path sidecar, Path absJar, AgentJarStat st) throws IOException {
        List<String> lines = Files.readAllLines(sidecar, StandardCharsets.UTF_8);
        if (lines.size() != 5
                || !DIGEST_SIDECAR_TAG.equals(lines.get(0))
                || !("path=" + absJar).equals(lines.get(1))
                || !("identity=" + st.identity).equals(lines.get(2))
                || !lines.get(3).startsWith("recorded=")
                || !lines.get(4).startsWith("sha256=")) {
            return null;
        }
        long recorded;
        try {
            recorded = Long.parseLong(lines.get(3).substring("recorded=".length()));
        } catch (NumberFormatException e) {
            return null;
        }
        String sha = lines.get(4).substring("sha256=".length());
        if (sha.length() != 64) {
            return null;
        }
        for (int i = 0; i < 64; i++) {
            char ch = sha.charAt(i);
            if (!((ch >= '0' && ch <= '9') || (ch >= 'a' && ch <= 'f'))) {
                return null;
            }
        }
        return isOutsideRacyWindow(st, recorded) ? sha : null;
    }

    static void writeDigestSidecar(Path sidecar, Path absJar, AgentJarStat st, long recordedMillis, String sha)
            throws IOException {
        String content = DIGEST_SIDECAR_TAG + "\npath=" + absJar + "\nidentity=" + st.identity
                + "\nrecorded=" + recordedMillis + "\nsha256=" + sha + "\n";
        Path dir = sidecar.getParent();
        Path tmp = POSIX_SUPPORTED
                ? Files.createTempFile(dir, "agent-digest-tmp-", ".txt",
                        PosixFilePermissions.asFileAttribute(FILE_PERMS))
                : Files.createTempFile(dir, "agent-digest-tmp-", ".txt");
        try {
            Files.write(tmp, content.getBytes(StandardCharsets.UTF_8));
            finalizeTempBootJar(tmp, sidecar);
        } finally {
            Files.deleteIfExists(tmp);
        }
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
