package dev.rewind.rt;

import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.net.InetAddress;
import java.net.UnknownHostException;
import java.nio.charset.StandardCharsets;
import java.nio.file.AtomicMoveNotSupportedException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.nio.file.StandardCopyOption;
import java.security.MessageDigest;
import java.security.NoSuchAlgorithmException;
import java.util.ArrayList;
import java.util.Collections;
import java.util.Comparator;
import java.util.HashMap;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Objects;
import java.util.Set;
import java.util.TreeMap;
import java.util.TreeSet;
import java.util.regex.Pattern;

/**
 * Thread-safe, PRNG-free recorder producing deterministic {@code rewind-manifest/v1} JSON
 * manifests, plus {@link TempPathTracker} for cross-scope temp-path collision detection.
 */
public final class RewindManifestRecorder {

    public static final String SCHEMA_VERSION = "rewind-manifest/v1";
    public static final TempPathTracker PROCESS_TEMP_TRACKER = new TempPathTracker();

    private static final String ENV_DECLARED_TEST_INPUTS = "REWIND_DECLARED_TEST_INPUTS";
    private static final String PROP_DECLARED_TEST_INPUTS = "rewind.declaredTestInputs";
    private static final String ENV_PLAINTEXT_MANIFEST = "REWIND_MANIFEST_PLAINTEXT";
    private static final String PROP_PLAINTEXT_ENV = "rewind.manifest.plaintextEnv";
    private static final Set<String> SAFE_PLAINTEXT_KEYS = Collections.unmodifiableSet(new java.util.HashSet<>(
            java.util.Arrays.asList(
                    "TZ",
                    "LANG",
                    "LC_ALL",
                    "LC_CTYPE",
                    "JAVA_HOME",
                    "os.name",
                    "os.arch",
                    "os.version",
                    "java.version",
                    "java.vendor",
                    "file.encoding",
                    "line.separator",
                    "path.separator",
                    "user.timezone",
                    "user.language",
                    "user.country"
            )));
    private static final Pattern SPLIT_PATTERN =
            Pattern.compile(Pattern.quote(File.pathSeparator) + "|,|\\r?\\n");
    private static final int MAX_STACK_FRAMES = 16;

    private final Object lock = new Object();
    private final String runId;
    private final Path realProjectRoot;
    private final Path realRunDir;
    private final Path realHomeDir;
    private final Path realJavaHome;

    private final Map<String, FileReadEntry> filesRead = new TreeMap<>();
    private final Map<String, String> envRead = new TreeMap<>();
    private final Map<String, String> sysPropsRead = new TreeMap<>();
    private long clockReadsCount = 0L;
    private final Set<String> clockApis = new TreeSet<>();
    private long entropyReads = 0L;
    private final Map<NetEndpointKey, Boolean> networkEndpoints = new HashMap<>();
    private final List<SubprocessEntry> subprocesses = new ArrayList<>();
    private final Set<String> classesLoaded = new TreeSet<>();
    private final Set<String> capabilities = new TreeSet<>();
    private final List<ArtifactWriterEntry> artifactWriters = new ArrayList<>();
    private final Set<String> undeclaredInputs = new TreeSet<>();
    private final Set<String> tempCollisions = new TreeSet<>();

    private String cachedDeclaredSpec = null;
    private List<Path> cachedDeclaredPaths = Collections.emptyList();

    public RewindManifestRecorder(String runId, Path projectRoot, Path runDir) {
        this.runId = runId;
        this.realProjectRoot = projectRoot != null ? resolveRealPath(projectRoot) : null;
        this.realRunDir = runDir != null ? resolveRealPath(runDir) : null;
        this.realHomeDir = resolveOptionalDir(System.getProperty("user.home"));
        this.realJavaHome = resolveOptionalDir(System.getProperty("java.home"));
    }

    public void recordFileRead(Path rawPath) {
        if (rawPath == null) {
            return;
        }
        Path realPath = resolveRealPath(rawPath);
        if (isUnderRunDir(realPath)) {
            return;
        }
        if (!Files.isRegularFile(realPath)) {
            return;
        }

        String sha256;
        long size = 0L;
        try {
            MessageDigest md = MessageDigest.getInstance("SHA-256");
            byte[] buf = new byte[65536];
            try (InputStream in = Files.newInputStream(realPath)) {
                int n;
                while ((n = in.read(buf)) >= 0) {
                    if (n > 0) {
                        md.update(buf, 0, n);
                        size += n;
                    }
                }
            }
            sha256 = EventLog.toLowerHex(md.digest());
        } catch (IOException | NoSuchAlgorithmException e) {
            return;
        }

        String normPath = normalizeManifestPath(realPath);
        boolean undeclared = hasDeclaredTestInputs() && !isDeclaredTestInputResolved(realPath);
        synchronized (lock) {
            filesRead.put(normPath, new FileReadEntry(normPath, sha256, size));
            recordFsCapabilityLocked(realPath);
            if (undeclared) {
                undeclaredInputs.add(normPath);
            }
        }
    }

    public void recordFsAccess(Path rawPath) {
        if (rawPath == null) {
            return;
        }
        Path realPath = resolveRealPath(rawPath);
        synchronized (lock) {
            recordFsCapabilityLocked(realPath);
        }
    }

    public void recordFileWrite(
            Path rawPath,
            String op,
            String loc,
            String threadName,
            StackTraceElement[] stack
    ) {
        if (rawPath == null) {
            return;
        }
        Path realPath = resolveRealPath(rawPath);
        if (isUnderRunDir(realPath)) {
            return;
        }
        String normPath = normalizeManifestPath(realPath);
        List<String> compactStack = compactStackFrames(stack);
        ArtifactWriterEntry entry = new ArtifactWriterEntry(
                normPath,
                op != null ? op : "",
                loc != null ? loc : "",
                threadName != null ? threadName : "",
                compactStack
        );
        synchronized (lock) {
            recordFsCapabilityLocked(realPath);
            artifactWriters.add(entry);
        }
    }

    public void recordEnvRead(String key, String value) {
        if (key == null) {
            return;
        }
        String stored = redactManifestValue(key, value);
        synchronized (lock) {
            envRead.put(key, stored);
        }
    }

    public void recordSysPropRead(String key, String value) {
        if (key == null) {
            return;
        }
        String stored = redactManifestValue(key, value);
        synchronized (lock) {
            sysPropsRead.put(key, stored);
        }
    }

    private static String redactManifestValue(String key, String value) {
        if (value == null) {
            return null;
        }
        if (isPlaintextEnvEnabled() || SAFE_PLAINTEXT_KEYS.contains(key)) {
            return value;
        }
        return sha256Prefixed(value);
    }

    private static boolean isPlaintextEnvEnabled() {
        String prop = System.getProperty(PROP_PLAINTEXT_ENV);
        if (prop != null) {
            String trimmed = prop.trim();
            if ("true".equalsIgnoreCase(trimmed) || "1".equals(trimmed)) {
                return true;
            }
        }
        String env = System.getenv(ENV_PLAINTEXT_MANIFEST);
        if (env != null) {
            String trimmed = env.trim();
            if ("1".equals(trimmed) || "true".equalsIgnoreCase(trimmed)) {
                return true;
            }
        }
        return false;
    }

    private static String sha256Prefixed(String value) {
        try {
            MessageDigest md = MessageDigest.getInstance("SHA-256");
            return "sha256:" + EventLog.toLowerHex(md.digest(value.getBytes(StandardCharsets.UTF_8)));
        } catch (NoSuchAlgorithmException e) {
            throw new IllegalStateException("SHA-256 unavailable", e);
        }
    }

    public void recordClockRead(String api) {
        synchronized (lock) {
            clockReadsCount++;
            if (api != null && !api.isEmpty()) {
                clockApis.add(api);
            }
        }
    }

    public void recordEntropyRead(long count) {
        synchronized (lock) {
            entropyReads += count;
        }
    }

    public void recordNetworkEndpoint(
            String host,
            Integer port,
            String direction,
            boolean loopbackOwnedByTree
    ) {
        String cleanHost = host == null ? "" : host.trim();
        String cleanDir = direction == null ? "" : direction;
        NetEndpointKey key = new NetEndpointKey(cleanHost, port, cleanDir);
        boolean isLoopback = isLoopbackHost(cleanHost);
        synchronized (lock) {
            Boolean prev = networkEndpoints.get(key);
            networkEndpoints.put(key, (prev != null && prev) || loopbackOwnedByTree);
            capabilities.add(isLoopback ? "net:loopback" : "net:external");
        }
    }

    public SubprocessEntry recordSubprocess(List<String> argv, String cwd, Integer exitCode) {
        List<String> argvCopy = argv == null ? Collections.emptyList() : new ArrayList<>(argv);
        Path cwdPath = (cwd == null || cwd.isEmpty()) ? Paths.get("") : Paths.get(cwd);
        String normCwd = normalizeManifestPath(resolveRealPath(cwdPath));
        SubprocessEntry entry = new SubprocessEntry(argvCopy, normCwd, exitCode);
        synchronized (lock) {
            subprocesses.add(entry);
            if (!argvCopy.isEmpty()) {
                String exe = argvCopy.get(0);
                if (exe != null && !exe.isEmpty()) {
                    String base = basename(exe);
                    if (!base.isEmpty()) {
                        capabilities.add("exec:" + base);
                    }
                }
            }
        }
        return entry;
    }

    public void updateSubprocessExitCode(SubprocessEntry entry, Integer exitCode) {
        if (entry == null) {
            return;
        }
        synchronized (lock) {
            entry.exitCode = exitCode;
        }
    }

    public void recordClassLoaded(String className) {
        if (className == null || className.isEmpty() || className.startsWith("dev.rewind.")) {
            return;
        }
        synchronized (lock) {
            classesLoaded.add(className);
        }
    }

    public void recordTempCollision(String collision) {
        if (collision == null || collision.isEmpty()) {
            return;
        }
        synchronized (lock) {
            tempCollisions.add(collision);
        }
    }

    public boolean hasDeclaredTestInputs() {
        String spec = readDeclaredInputsSpec();
        return spec != null && !spec.trim().isEmpty();
    }

    public boolean isDeclaredTestInput(Path rawPath) {
        if (rawPath == null) {
            return false;
        }
        return isDeclaredTestInputResolved(resolveRealPath(rawPath));
    }

    public void writeToFile(Path manifestPath) throws IOException {
        Objects.requireNonNull(manifestPath, "manifestPath");
        String json = toCanonicalJson();
        Path absOut = manifestPath.toAbsolutePath();
        Path parent = absOut.getParent();
        if (parent != null) {
            Files.createDirectories(parent);
        }
        Path tmp = Files.createTempFile(
                parent != null ? parent : Paths.get("."),
                absOut.getFileName().toString() + ".",
                ".tmp"
        );
        try {
            RewindCompat.writeUtf8(tmp, json);
            try {
                Files.move(tmp, absOut, StandardCopyOption.REPLACE_EXISTING, StandardCopyOption.ATOMIC_MOVE);
            } catch (AtomicMoveNotSupportedException ignored) {
                Files.move(tmp, absOut, StandardCopyOption.REPLACE_EXISTING);
            }
        } finally {
            Files.deleteIfExists(tmp);
        }
    }

    String toCanonicalJson() {
        List<ArtifactWriterEntry> writersSnap;
        List<String> capsSnap;
        List<String> classesSnap;
        long clockCountSnap;
        List<String> clockApisSnap;
        long entropySnap;
        Map<String, String> envSnap;
        List<FileReadEntry> filesSnap;
        List<NetEndpointRecord> netSnap;
        List<SubprocessSnapshot> subprocSnap;
        Map<String, String> sysPropsSnap;
        List<String> collisionsSnap;
        List<String> undeclaredSnap;

        synchronized (lock) {
            writersSnap = new ArrayList<>(artifactWriters);
            capsSnap = new ArrayList<>(capabilities);
            classesSnap = new ArrayList<>(classesLoaded);
            clockCountSnap = clockReadsCount;
            clockApisSnap = new ArrayList<>(clockApis);
            entropySnap = entropyReads;
            envSnap = new TreeMap<>(envRead);
            filesSnap = new ArrayList<>(filesRead.values());

            netSnap = new ArrayList<>(networkEndpoints.size());
            for (Map.Entry<NetEndpointKey, Boolean> e : networkEndpoints.entrySet()) {
                netSnap.add(new NetEndpointRecord(
                        e.getKey().host,
                        e.getKey().port,
                        e.getKey().direction,
                        e.getValue() != null && e.getValue()
                ));
            }
            netSnap.sort(Comparator
                    .comparing((NetEndpointRecord r) -> r.direction)
                    .thenComparing(r -> r.host)
                    .thenComparingInt(r -> r.port == null ? -1 : r.port)
                    .thenComparing(r -> r.loopbackOwnedByTree));

            subprocSnap = new ArrayList<>(subprocesses.size());
            for (SubprocessEntry se : subprocesses) {
                subprocSnap.add(new SubprocessSnapshot(se.argv, se.cwd, se.exitCode));
            }
            subprocSnap.sort((a, b) -> {
                int c = compareStringLists(a.argv, b.argv);
                if (c != 0) {
                    return c;
                }
                c = a.cwd.compareTo(b.cwd);
                if (c != 0) {
                    return c;
                }
                int ea = a.exitCode == null ? Integer.MIN_VALUE : a.exitCode;
                int eb = b.exitCode == null ? Integer.MIN_VALUE : b.exitCode;
                return Integer.compare(ea, eb);
            });

            sysPropsSnap = new TreeMap<>(sysPropsRead);
            collisionsSnap = new ArrayList<>(tempCollisions);
            undeclaredSnap = new ArrayList<>(undeclaredInputs);
        }

        StringBuilder sb = new StringBuilder(512);
        sb.append("{\n");

        // Top-level fields in alphabetical key order for canonical output.
        sb.append("  \"artifactWriters\": ");
        appendArtifactWriters(sb, writersSnap);
        sb.append(",\n");

        sb.append("  \"capabilities\": ");
        appendStringArray(sb, capsSnap);
        sb.append(",\n");

        sb.append("  \"classesLoaded\": ");
        appendStringArray(sb, classesSnap);
        sb.append(",\n");

        sb.append("  \"clockReads\": {\n");
        sb.append("    \"apis\": ");
        appendStringArray(sb, clockApisSnap);
        sb.append(",\n");
        sb.append("    \"count\": ").append(clockCountSnap).append('\n');
        sb.append("  },\n");

        sb.append("  \"entropyReads\": ").append(entropySnap).append(",\n");

        sb.append("  \"envRead\": ");
        appendStringMap(sb, envSnap);
        sb.append(",\n");

        sb.append("  \"filesRead\": ");
        appendFilesRead(sb, filesSnap);
        sb.append(",\n");

        sb.append("  \"networkEndpoints\": ");
        appendNetworkEndpoints(sb, netSnap);
        sb.append(",\n");

        sb.append("  \"runId\": ");
        appendJsonStringOrNull(sb, runId);
        sb.append(",\n");

        sb.append("  \"schemaVersion\": ");
        EventLog.appendJsonString(sb, SCHEMA_VERSION);
        sb.append(",\n");

        sb.append("  \"subprocesses\": ");
        appendSubprocesses(sb, subprocSnap);
        sb.append(",\n");

        sb.append("  \"sysPropsRead\": ");
        appendStringMap(sb, sysPropsSnap);

        if (!collisionsSnap.isEmpty()) {
            sb.append(",\n  \"tempCollisions\": ");
            appendStringArray(sb, collisionsSnap);
        }
        if (!undeclaredSnap.isEmpty()) {
            sb.append(",\n  \"undeclaredInputs\": ");
            appendStringArray(sb, undeclaredSnap);
        }

        sb.append("\n}\n");
        return sb.toString();
    }

    private boolean isDeclaredTestInputResolved(Path realPath) {
        // Temp paths are scratch, except inside a project that itself lives under a temp root (a CI checkout
        // in /tmp): its files are real inputs and must still be reported when undeclared (F-RTSOUND-22).
        boolean inProject = realProjectRoot != null && isSubpath(realPath, realProjectRoot)
                && !isTempRoot(realProjectRoot);
        if (isUnderRunDir(realPath) || (isTempPath(realPath) && !inProject)) {
            return true;
        }
        List<Path> declared = getDeclaredInputPaths();
        for (Path root : declared) {
            if (isSubpath(realPath, root)) {
                return true;
            }
        }
        return false;
    }

    private List<Path> getDeclaredInputPaths() {
        String rawSpec = readDeclaredInputsSpec();
        if (rawSpec == null || rawSpec.trim().isEmpty()) {
            return Collections.emptyList();
        }
        synchronized (lock) {
            if (Objects.equals(rawSpec, cachedDeclaredSpec)) {
                return cachedDeclaredPaths;
            }
            List<Path> parsed = parseDeclaredInputPaths(rawSpec.trim(), realProjectRoot);
            cachedDeclaredSpec = rawSpec;
            cachedDeclaredPaths = parsed;
            return parsed;
        }
    }

    private static String readDeclaredInputsSpec() {
        String prop = System.getProperty(PROP_DECLARED_TEST_INPUTS);
        if (prop != null && !prop.trim().isEmpty()) {
            return prop;
        }
        return System.getenv(ENV_DECLARED_TEST_INPUTS);
    }

    private static List<Path> parseDeclaredInputPaths(String spec, Path projectRoot) {
        List<String> tokens = new ArrayList<>();
        Path specPath = null;
        try {
            specPath = Paths.get(spec);
        } catch (Exception ignored) {
            // Treat invalid path syntax as inline delimiter-separated list.
        }
        if (specPath != null && Files.isRegularFile(specPath)) {
            try {
                String content = RewindCompat.readUtf8(specPath).trim();
                if (content.startsWith("[")) {
                    tokens.addAll(parseJsonStringArray(content));
                } else {
                    for (String line : content.split("\\r?\\n")) {
                        String trimmed = line.trim();
                        if (!trimmed.isEmpty()) {
                            tokens.add(trimmed);
                        }
                    }
                }
            } catch (IOException ignored) {
                return Collections.emptyList();
            }
        } else {
            for (String part : SPLIT_PATTERN.split(spec)) {
                String trimmed = part.trim();
                if (!trimmed.isEmpty()) {
                    tokens.add(trimmed);
                }
            }
        }

        List<Path> resolved = new ArrayList<>(tokens.size());
        for (String tok : tokens) {
            try {
                Path p = Paths.get(tok);
                if (!p.isAbsolute() && projectRoot != null) {
                    p = projectRoot.resolve(p);
                }
                resolved.add(resolveRealPath(p));
            } catch (Exception ignored) {
                // Skip malformed entry.
            }
        }
        return Collections.unmodifiableList(resolved);
    }

    private static List<String> parseJsonStringArray(String json) {
        List<String> out = new ArrayList<>();
        int i = 0;
        int len = json.length();
        while (i < len && Character.isWhitespace(json.charAt(i))) {
            i++;
        }
        if (i >= len || json.charAt(i) != '[') {
            return out;
        }
        i++;
        while (i < len) {
            while (i < len && (Character.isWhitespace(json.charAt(i)) || json.charAt(i) == ',')) {
                i++;
            }
            if (i >= len || json.charAt(i) == ']') {
                break;
            }
            if (json.charAt(i) != '"') {
                break;
            }
            i++;
            StringBuilder sb = new StringBuilder();
            while (i < len) {
                char c = json.charAt(i++);
                if (c == '"') {
                    out.add(sb.toString());
                    break;
                }
                if (c == '\\' && i < len) {
                    char esc = json.charAt(i++);
                    switch (esc) {
                        case '"': sb.append('"'); break;
                        case '\\': sb.append('\\'); break;
                        case '/': sb.append('/'); break;
                        case 'b': sb.append('\b'); break;
                        case 'f': sb.append('\f'); break;
                        case 'n': sb.append('\n'); break;
                        case 'r': sb.append('\r'); break;
                        case 't': sb.append('\t'); break;
                        case 'u':
                            if (i + 4 <= len) {
                                try {
                                    sb.append((char) Integer.parseInt(json.substring(i, i + 4), 16));
                                    i += 4;
                                } catch (NumberFormatException ignored) {
                                    // Ignore malformed escape.
                                }
                            }
                            break;
                        default:
                            sb.append(esc);
                            break;
                    }
                } else {
                    sb.append(c);
                }
            }
        }
        return out;
    }

    private void recordFsCapabilityLocked(Path realPath) {
        if (isUnderRunDir(realPath)) {
            return;
        }
        if (realProjectRoot != null && isSubpath(realPath, realProjectRoot)) {
            return;
        }
        if (realJavaHome != null && isSubpath(realPath, realJavaHome)) {
            return;
        }
        if (realHomeDir != null
                && isSubpath(realPath, realHomeDir)
                && (!isTempOrDevPath(realPath) || isTempOrDevPath(realHomeDir))) {
            capabilities.add("fs:home");
            capabilities.add("fs:outside_project");
            return;
        }
        if (isTempOrDevPath(realPath)) {
            return;
        }
        capabilities.add("fs:outside_project");
    }

    private boolean isUnderRunDir(Path realPath) {
        return realRunDir != null && isSubpath(realPath, realRunDir);
    }

    private String normalizeManifestPath(Path realPath) {
        if (realProjectRoot != null && isSubpath(realPath, realProjectRoot)) {
            String rel = realProjectRoot.relativize(realPath).toString().replace(File.separatorChar, '/');
            return rel.isEmpty() ? "." : rel;
        }
        String posix = realPath.toString().replace(File.separatorChar, '/');
        return normalizeMacTmpPrefix(posix);
    }

    private static Path resolveOptionalDir(String raw) {
        if (raw == null || raw.trim().isEmpty()) {
            return null;
        }
        Path resolved = resolveRealPath(Paths.get(raw));
        if ("/".equals(resolved.toString())) {
            return null;
        }
        return resolved;
    }

    private static Path resolveRealPath(Path rawPath) {
        Path abs = rawPath.toAbsolutePath().normalize();
        try {
            return abs.toRealPath();
        } catch (IOException ignored) {
            // Walk up until an existing ancestor can be canonicalized (e.g. /tmp -> /private/tmp).
            List<Path> tail = new ArrayList<>();
            Path cur = abs;
            while (cur != null && !Files.exists(cur)) {
                Path name = cur.getFileName();
                if (name != null) {
                    tail.add(name);
                }
                cur = cur.getParent();
            }
            if (cur != null) {
                try {
                    Path base = cur.toRealPath();
                    for (int i = tail.size() - 1; i >= 0; i--) {
                        base = base.resolve(tail.get(i));
                    }
                    return base.normalize();
                } catch (IOException ignored2) {
                    return abs;
                }
            }
            return abs;
        }
    }

    private static boolean isSubpath(Path path, Path root) {
        return path != null && root != null && path.startsWith(root);
    }

    private static String normalizeMacTmpPrefix(String posixPath) {
        if ("/private/tmp".equals(posixPath)) {
            return "/tmp";
        }
        if (posixPath.startsWith("/private/tmp/")) {
            return "/tmp/" + posixPath.substring("/private/tmp/".length());
        }
        if ("/private/var/tmp".equals(posixPath)) {
            return "/var/tmp";
        }
        if (posixPath.startsWith("/private/var/tmp/")) {
            return "/var/tmp/" + posixPath.substring("/private/var/tmp/".length());
        }
        return posixPath;
    }

    private static List<Path> tempRootPaths() {
        List<Path> roots = new ArrayList<>(6);
        String sysTmp = System.getProperty("java.io.tmpdir");
        if (sysTmp != null && !sysTmp.trim().isEmpty()) {
            addUniquePath(roots, Paths.get(sysTmp));
        }
        addUniquePath(roots, Paths.get("/tmp"));
        addUniquePath(roots, Paths.get("/private/tmp"));
        addUniquePath(roots, Paths.get("/var/tmp"));
        addUniquePath(roots, Paths.get("/private/var/tmp"));
        return roots;
    }

    private static void addUniquePath(List<Path> roots, Path candidate) {
        Path abs = candidate.toAbsolutePath().normalize();
        if (!roots.contains(abs)) {
            roots.add(abs);
        }
        Path real = resolveRealPath(abs);
        if (!roots.contains(real)) {
            roots.add(real);
        }
    }

    private static boolean isTempPath(Path realPath) {
        for (Path root : tempRootPaths()) {
            if (isSubpath(realPath, root)) {
                return true;
            }
        }
        return false;
    }

    private static boolean isTempRoot(Path realPath) {
        return tempRootPaths().contains(realPath);
    }

    private static boolean isTempOrDevPath(Path realPath) {
        if (isSubpath(realPath, Paths.get("/dev"))) {
            return true;
        }
        return isTempPath(realPath);
    }

    private static boolean isLoopbackHost(String host) {
        if (host == null) {
            return false;
        }
        String cleaned = host.trim().toLowerCase(Locale.ROOT);
        if (cleaned.startsWith("[") && cleaned.endsWith("]") && cleaned.length() >= 2) {
            cleaned = cleaned.substring(1, cleaned.length() - 1);
        }
        int zoneIdx = cleaned.indexOf('%');
        if (zoneIdx >= 0) {
            cleaned = cleaned.substring(0, zoneIdx);
        }
        if ("localhost".equals(cleaned)
                || "localhost.localdomain".equals(cleaned)
                || "::1".equals(cleaned)
                || "0:0:0:0:0:0:0:1".equals(cleaned)) {
            return true;
        }
        if (cleaned.startsWith("127.")) {
            return true;
        }
        if (isNumericIpLiteral(cleaned)) {
            try {
                return InetAddress.getByName(cleaned).isLoopbackAddress();
            } catch (UnknownHostException ignored) {
                return false;
            }
        }
        return false;
    }

    private static boolean isNumericIpLiteral(String host) {
        if (host.isEmpty()) {
            return false;
        }
        boolean hasColon = false;
        boolean hasDot = false;
        for (int i = 0; i < host.length(); i++) {
            char c = host.charAt(i);
            if (c == ':') {
                hasColon = true;
            } else if (c == '.') {
                hasDot = true;
            } else if ((c < '0' || c > '9') && (c < 'a' || c > 'f')) {
                return false;
            }
        }
        if (hasColon) {
            return true;
        }
        if (!hasDot) {
            return false;
        }
        for (int i = 0; i < host.length(); i++) {
            char c = host.charAt(i);
            if ((c < '0' || c > '9') && c != '.') {
                return false;
            }
        }
        return true;
    }

    private static String basename(String executable) {
        int slash = Math.max(executable.lastIndexOf('/'), executable.lastIndexOf('\\'));
        return slash >= 0 ? executable.substring(slash + 1) : executable;
    }

    private static List<String> compactStackFrames(StackTraceElement[] stack) {
        if (stack == null || stack.length == 0) {
            return Collections.emptyList();
        }
        List<String> frames = new ArrayList<>(Math.min(stack.length, MAX_STACK_FRAMES));
        for (StackTraceElement ste : stack) {
            if (ste == null) {
                continue;
            }
            String cls = ste.getClassName();
            if (cls.startsWith("dev.rewind.")) {
                continue;
            }
            if ("java.lang.Thread".equals(cls) && "getStackTrace".equals(ste.getMethodName())) {
                continue;
            }
            StringBuilder frame = new StringBuilder(64);
            frame.append(cls).append('.').append(ste.getMethodName()).append('(');
            if (ste.isNativeMethod()) {
                frame.append("Native Method");
            } else if (ste.getFileName() != null) {
                frame.append(ste.getFileName());
                if (ste.getLineNumber() >= 0) {
                    frame.append(':').append(ste.getLineNumber());
                }
            } else {
                frame.append("Unknown Source");
            }
            frame.append(')');
            frames.add(frame.toString());
            if (frames.size() >= MAX_STACK_FRAMES) {
                break;
            }
        }
        return frames;
    }

    private static int compareStringLists(List<String> a, List<String> b) {
        int min = Math.min(a.size(), b.size());
        for (int i = 0; i < min; i++) {
            int c = a.get(i).compareTo(b.get(i));
            if (c != 0) {
                return c;
            }
        }
        return Integer.compare(a.size(), b.size());
    }

    private static void appendJsonStringOrNull(StringBuilder sb, String val) {
        if (val == null) {
            sb.append("null");
        } else {
            EventLog.appendJsonString(sb, val);
        }
    }

    private static void appendStringArray(StringBuilder sb, List<String> items) {
        if (items.isEmpty()) {
            sb.append("[]");
            return;
        }
        sb.append('[');
        for (int i = 0; i < items.size(); i++) {
            if (i > 0) {
                sb.append(", ");
            }
            EventLog.appendJsonString(sb, items.get(i));
        }
        sb.append(']');
    }

    private static void appendStringMap(StringBuilder sb, Map<String, String> map) {
        if (map.isEmpty()) {
            sb.append("{}");
            return;
        }
        sb.append("{\n");
        int idx = 0;
        int size = map.size();
        for (Map.Entry<String, String> e : map.entrySet()) {
            sb.append("    ");
            EventLog.appendJsonString(sb, e.getKey());
            sb.append(": ");
            appendJsonStringOrNull(sb, e.getValue());
            if (++idx < size) {
                sb.append(',');
            }
            sb.append('\n');
        }
        sb.append("  }");
    }

    private static void appendFilesRead(StringBuilder sb, List<FileReadEntry> entries) {
        if (entries.isEmpty()) {
            sb.append("[]");
            return;
        }
        sb.append("[\n");
        for (int i = 0; i < entries.size(); i++) {
            FileReadEntry e = entries.get(i);
            sb.append("    {\"path\": ");
            EventLog.appendJsonString(sb, e.path);
            sb.append(", \"sha256\": ");
            EventLog.appendJsonString(sb, e.sha256);
            sb.append(", \"size\": ").append(e.size).append('}');
            if (i + 1 < entries.size()) {
                sb.append(',');
            }
            sb.append('\n');
        }
        sb.append("  ]");
    }

    private static void appendNetworkEndpoints(StringBuilder sb, List<NetEndpointRecord> entries) {
        if (entries.isEmpty()) {
            sb.append("[]");
            return;
        }
        sb.append("[\n");
        for (int i = 0; i < entries.size(); i++) {
            NetEndpointRecord e = entries.get(i);
            sb.append("    {\"direction\": ");
            EventLog.appendJsonString(sb, e.direction);
            sb.append(", \"host\": ");
            EventLog.appendJsonString(sb, e.host);
            sb.append(", \"loopbackOwnedByTree\": ").append(e.loopbackOwnedByTree);
            sb.append(", \"port\": ").append(e.port == null ? "null" : e.port.toString()).append('}');
            if (i + 1 < entries.size()) {
                sb.append(',');
            }
            sb.append('\n');
        }
        sb.append("  ]");
    }

    private static void appendSubprocesses(StringBuilder sb, List<SubprocessSnapshot> entries) {
        if (entries.isEmpty()) {
            sb.append("[]");
            return;
        }
        sb.append("[\n");
        for (int i = 0; i < entries.size(); i++) {
            SubprocessSnapshot e = entries.get(i);
            sb.append("    {\"argv\": ");
            appendStringArray(sb, e.argv);
            sb.append(", \"cwd\": ");
            EventLog.appendJsonString(sb, e.cwd);
            sb.append(", \"exitCode\": ").append(e.exitCode == null ? "null" : e.exitCode.toString()).append('}');
            if (i + 1 < entries.size()) {
                sb.append(',');
            }
            sb.append('\n');
        }
        sb.append("  ]");
    }

    private static void appendArtifactWriters(StringBuilder sb, List<ArtifactWriterEntry> entries) {
        if (entries.isEmpty()) {
            sb.append("[]");
            return;
        }
        sb.append("[\n");
        for (int i = 0; i < entries.size(); i++) {
            ArtifactWriterEntry e = entries.get(i);
            sb.append("    {\"loc\": ");
            EventLog.appendJsonString(sb, e.loc);
            sb.append(", \"op\": ");
            EventLog.appendJsonString(sb, e.op);
            sb.append(", \"path\": ");
            EventLog.appendJsonString(sb, e.path);
            sb.append(", \"stack\": ");
            appendStringArray(sb, e.stack);
            sb.append(", \"thread\": ");
            EventLog.appendJsonString(sb, e.thread);
            sb.append('}');
            if (i + 1 < entries.size()) {
                sb.append(',');
            }
            sb.append('\n');
        }
        sb.append("  ]");
    }

    /**
     * Thread-safe tracker for cross-scope collisions on shared temporary paths.
     */
    public static final class TempPathTracker {
        private final Object lock = new Object();
        private final Map<String, Set<String>> writers = new HashMap<>();
        private final Map<String, Set<String>> readers = new HashMap<>();

        public static String normalizeTempPath(Path rawPath, Path runDir) {
            if (rawPath == null) {
                return null;
            }
            Path realPath = resolveRealPath(rawPath);
            boolean insideTemp = false;
            for (Path root : tempRootPaths()) {
                if (!realPath.equals(root) && isSubpath(realPath, root)) {
                    insideTemp = true;
                    break;
                }
            }
            if (!insideTemp) {
                return null;
            }
            if (runDir != null) {
                Path realRunDir = resolveRealPath(runDir);
                if (isSubpath(realPath, realRunDir)) {
                    return null;
                }
            }
            return normalizeMacTmpPrefix(realPath.toString().replace(File.separatorChar, '/'));
        }

        public String recordAccess(String scopeId, Path rawPath, String op, Path runDir) {
            String myOp = normalizeOp(op);
            if (myOp == null || scopeId == null) {
                return null;
            }
            String normPath = normalizeTempPath(rawPath, runDir);
            if (normPath == null) {
                return null;
            }
            synchronized (lock) {
                Set<String> pathWriters = writers.computeIfAbsent(normPath, k -> new TreeSet<>());
                Set<String> pathReaders = readers.computeIfAbsent(normPath, k -> new TreeSet<>());

                String collision = null;
                for (String other : pathWriters) {
                    if (!other.equals(scopeId)) {
                        collision = "Temp path collision on " + normPath + ": "
                                + other + " (write) vs " + scopeId + " (" + myOp + ")";
                        break;
                    }
                }
                if (collision == null && "write".equals(myOp)) {
                    for (String other : pathReaders) {
                        if (!other.equals(scopeId)) {
                            collision = "Temp path collision on " + normPath + ": "
                                    + other + " (read) vs " + scopeId + " (write)";
                            break;
                        }
                    }
                }
                if ("write".equals(myOp)) {
                    pathWriters.add(scopeId);
                } else {
                    pathReaders.add(scopeId);
                }
                return collision;
            }
        }

        public void clear() {
            synchronized (lock) {
                writers.clear();
                readers.clear();
            }
        }

        private static String normalizeOp(String op) {
            if (op == null) {
                return null;
            }
            String low = op.trim().toLowerCase(Locale.ROOT);
            if ("write".equals(low)
                    || "fs.write".equals(low)
                    || "fs.delete".equals(low)
                    || "fs.mkdir".equals(low)
                    || "delete".equals(low)
                    || "mkdir".equals(low)) {
                return "write";
            }
            if ("read".equals(low) || "fs.read".equals(low)) {
                return "read";
            }
            return null;
        }
    }

    public static final class SubprocessEntry {
        final List<String> argv;
        final String cwd;
        volatile Integer exitCode;

        SubprocessEntry(List<String> argv, String cwd, Integer exitCode) {
            this.argv = Collections.unmodifiableList(new ArrayList<>(argv));
            this.cwd = cwd;
            this.exitCode = exitCode;
        }

        public Integer getExitCode() {
            return exitCode;
        }
    }

    private static final class SubprocessSnapshot {
        final List<String> argv;
        final String cwd;
        final Integer exitCode;

        SubprocessSnapshot(List<String> argv, String cwd, Integer exitCode) {
            this.argv = new ArrayList<>(argv);
            this.cwd = cwd;
            this.exitCode = exitCode;
        }
    }

    private static final class FileReadEntry {
        final String path;
        final String sha256;
        final long size;

        FileReadEntry(String path, String sha256, long size) {
            this.path = path;
            this.sha256 = sha256;
            this.size = size;
        }
    }

    private static final class ArtifactWriterEntry {
        final String path;
        final String op;
        final String loc;
        final String thread;
        final List<String> stack;

        ArtifactWriterEntry(String path, String op, String loc, String thread, List<String> stack) {
            this.path = path;
            this.op = op;
            this.loc = loc;
            this.thread = thread;
            this.stack = new ArrayList<>(stack);
        }
    }

    private static final class NetEndpointKey {
        final String host;
        final Integer port;
        final String direction;

        NetEndpointKey(String host, Integer port, String direction) {
            this.host = host;
            this.port = port;
            this.direction = direction;
        }

        @Override
        public boolean equals(Object o) {
            if (this == o) {
                return true;
            }
            if (!(o instanceof NetEndpointKey)) {
                return false;
            }
            NetEndpointKey that = (NetEndpointKey) o;
            return Objects.equals(host, that.host)
                    && Objects.equals(port, that.port)
                    && Objects.equals(direction, that.direction);
        }

        @Override
        public int hashCode() {
            return Objects.hash(host, port, direction);
        }
    }

    private static final class NetEndpointRecord {
        final String host;
        final Integer port;
        final String direction;
        final boolean loopbackOwnedByTree;

        NetEndpointRecord(String host, Integer port, String direction, boolean loopbackOwnedByTree) {
            this.host = host;
            this.port = port;
            this.direction = direction;
            this.loopbackOwnedByTree = loopbackOwnedByTree;
        }
    }
}
