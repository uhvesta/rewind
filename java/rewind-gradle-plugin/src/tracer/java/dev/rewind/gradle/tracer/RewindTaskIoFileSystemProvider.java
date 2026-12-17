package dev.rewind.gradle.tracer;

import java.io.File;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.lang.reflect.InvocationHandler;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.lang.reflect.Modifier;
import java.lang.reflect.Proxy;
import java.net.URI;
import java.nio.channels.AsynchronousFileChannel;
import java.nio.channels.FileChannel;
import java.nio.channels.SeekableByteChannel;
import java.nio.charset.StandardCharsets;
import java.nio.file.AccessMode;
import java.nio.file.CopyOption;
import java.nio.file.DirectoryStream;
import java.nio.file.FileStore;
import java.nio.file.FileSystem;
import java.nio.file.LinkOption;
import java.nio.file.OpenOption;
import java.nio.file.Path;
import java.nio.file.PathMatcher;
import java.nio.file.StandardOpenOption;
import java.nio.file.WatchEvent;
import java.nio.file.WatchKey;
import java.nio.file.WatchService;
import java.nio.file.attribute.AclFileAttributeView;
import java.nio.file.attribute.BasicFileAttributeView;
import java.nio.file.attribute.BasicFileAttributes;
import java.nio.file.attribute.DosFileAttributeView;
import java.nio.file.attribute.FileAttribute;
import java.nio.file.attribute.FileAttributeView;
import java.nio.file.attribute.FileOwnerAttributeView;
import java.nio.file.attribute.PosixFileAttributeView;
import java.nio.file.attribute.UserDefinedFileAttributeView;
import java.nio.file.attribute.UserPrincipalLookupService;
import java.nio.file.spi.FileSystemProvider;
import java.util.ArrayList;
import java.util.Collections;
import java.util.Iterator;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Map;
import java.util.Objects;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.regex.Pattern;

/**
 * Pure-JDK {@link FileSystemProvider} wrapper installed via
 * {@code -Djava.nio.file.spi.DefaultFileSystemProvider} to record file reads in forked
 * {@code JavaExec} and {@code Test} JVMs and persist a JSON manifest on JVM shutdown without
 * using {@code java.nio.file.Files} during initialization or shutdown.
 */
public class RewindTaskIoFileSystemProvider extends FileSystemProvider {
    private static final String PROP_MANIFEST = "rewind.taskIoManifest";
    private static final String PROP_TASK_PATH = "rewind.taskIoTaskPath";
    private static final String PROP_INVOCATION_ID = "rewind.taskIoInvocationId";

    private final FileSystemProvider delegate;
    private final ConcurrentHashMap<FileSystem, TracingFileSystem> wrappedFileSystems = new ConcurrentHashMap<>();
    private static final Set<String> recordedReads = Collections.newSetFromMap(new ConcurrentHashMap<>());
    private static final ConcurrentHashMap<String, Boolean> recordedReadEntries = new ConcurrentHashMap<>();
    private static final Set<String> recordedDirEnumerations = Collections.newSetFromMap(new ConcurrentHashMap<>());
    private static final Pattern TERMINAL_PID_SUFFIX = Pattern.compile(".*-pid[0-9]+$");
    private static final AtomicBoolean hookRegistered = new AtomicBoolean(false);

    public RewindTaskIoFileSystemProvider(FileSystemProvider delegate) {
        this.delegate = Objects.requireNonNull(delegate, "delegate");
    }

    private static void ensureHookRegistered() {
        if (hookRegistered.compareAndSet(false, true)) {
            try {
                Runtime.getRuntime().addShutdownHook(new Thread(RewindTaskIoFileSystemProvider::writeManifestSafely, "rewind-task-io-flush"));
            } catch (IllegalStateException ignored) {
                // Shutdown already in progress
            }
        }
    }

    private static boolean hasParentSegment(Path path) {
        for (int i = 0; i < path.getNameCount(); i++) {
            if ("..".equals(path.getName(i).toString())) {
                return true;
            }
        }
        return false;
    }

    private static boolean hasNoFollowLinks(OpenOption... options) {
        if (options == null) {
            return false;
        }
        for (OpenOption opt : options) {
            if (opt == LinkOption.NOFOLLOW_LINKS) {
                return true;
            }
        }
        return false;
    }

    private static boolean hasNoFollowLinks(Set<? extends OpenOption> options) {
        return options != null && options.contains(LinkOption.NOFOLLOW_LINKS);
    }

    private static boolean hasNoFollowLinks(LinkOption... options) {
        if (options == null) {
            return false;
        }
        for (LinkOption opt : options) {
            if (opt == LinkOption.NOFOLLOW_LINKS) {
                return true;
            }
        }
        return false;
    }

    private static boolean hasNoFollowLinks(CopyOption... options) {
        if (options == null) {
            return false;
        }
        for (CopyOption opt : options) {
            if (opt == LinkOption.NOFOLLOW_LINKS) {
                return true;
            }
        }
        return false;
    }

    private void recordReadPath(Path path) {
        recordReadPath(path, true);
    }

    private Path resolveExistingAncestorPlusSuffix(Path abs) {
        Path cur = abs;
        List<String> suffix = new ArrayList<>();
        while (cur != null) {
            try {
                Path real = cur.toRealPath();
                for (int i = suffix.size() - 1; i >= 0; i--) {
                    real = real.resolve(suffix.get(i));
                }
                return hasParentSegment(real) ? real : real.normalize();
            } catch (Throwable ignored) {
                Path fileName = cur.getFileName();
                if (fileName == null) {
                    break;
                }
                suffix.add(fileName.toString());
                cur = cur.getParent();
            }
        }
        return hasParentSegment(abs) ? abs : abs.normalize();
    }

    private boolean isDirectoryAtAccess(Path unwrapped, boolean followLinks) {
        try {
            BasicFileAttributes attrs = followLinks
                ? delegate.readAttributes(unwrapped, BasicFileAttributes.class)
                : delegate.readAttributes(unwrapped, BasicFileAttributes.class, LinkOption.NOFOLLOW_LINKS);
            return attrs != null && attrs.isDirectory();
        } catch (Throwable ignored) {
            return false;
        }
    }

    private void recordAccessEntry(Path resolvedPath, boolean isDirectory) {
        if (resolvedPath == null) {
            return;
        }
        String key = resolvedPath.toString();
        recordedReadEntries.merge(key, isDirectory, (a, b) -> Boolean.TRUE.equals(a) && Boolean.TRUE.equals(b));
    }

    private Path resolveAccessEntryPath(Path abs, boolean followLinks) {
        if (hasParentSegment(abs)) {
            try {
                return followLinks
                    ? abs.toRealPath()
                    : abs.toRealPath(LinkOption.NOFOLLOW_LINKS);
            } catch (Throwable ignored) {
                return abs;
            }
        }
        if (followLinks) {
            try {
                return abs.toRealPath();
            } catch (Throwable ignored) {
                // Target may not exist yet; fall through to resolve existing symlink ancestors.
            }
        } else {
            try {
                return abs.toRealPath(LinkOption.NOFOLLOW_LINKS);
            } catch (Throwable ignored) {
                // Missing leaf; fall through to resolve existing symlink ancestors.
            }
        }
        return resolveExistingAncestorPlusSuffix(abs);
    }

    private void recordReadPath(Path path, boolean followLinks) {
        if (path == null) {
            return;
        }
        String manifest = System.getProperty(PROP_MANIFEST);
        if (manifest == null || manifest.isEmpty()) {
            return;
        }
        ensureHookRegistered();
        Path unwrapped = unwrap(path);
        Path abs;
        try {
            abs = unwrapped.toAbsolutePath();
        } catch (Throwable t) {
            recordedReads.add(unwrapped.toString());
            recordedReadEntries.merge(unwrapped.toString(), Boolean.FALSE, (a, b) -> Boolean.TRUE.equals(a) && Boolean.TRUE.equals(b));
            return;
        }
        boolean isDir = isDirectoryAtAccess(abs, followLinks);
        if (hasParentSegment(abs)) {
            try {
                Path real = followLinks
                    ? abs.toRealPath()
                    : abs.toRealPath(LinkOption.NOFOLLOW_LINKS);
                recordedReads.add(real.toString());
                recordAccessEntry(real, isDir);
                return;
            } catch (Throwable ignored) {
                // Do not lexically normalize '..' across potential symlinks when target resolution fails.
                recordedReads.add(abs.toString());
                recordAccessEntry(abs, false);
                return;
            }
        }
        recordedReads.add(abs.normalize().toString());
        Path resolved = resolveAccessEntryPath(abs, followLinks);
        recordedReads.add(resolved.toString());
        recordAccessEntry(resolved, isDir);
    }

    private void recordDirEnumerationPath(Path dir) {
        if (dir == null) {
            return;
        }
        String manifest = System.getProperty(PROP_MANIFEST);
        if (manifest == null || manifest.isEmpty()) {
            return;
        }
        ensureHookRegistered();
        Path unwrapped = unwrap(dir);
        Path abs;
        try {
            abs = unwrapped.toAbsolutePath();
        } catch (Throwable t) {
            recordedDirEnumerations.add(unwrapped.toString());
            return;
        }
        Path resolved = resolveAccessEntryPath(abs, true);
        recordedDirEnumerations.add(resolved.toString());
    }

    private static final Set<String> recordedEnvReads = ConcurrentHashMap.newKeySet();
    private static final Set<String> recordedSysPropReads = ConcurrentHashMap.newKeySet();

    public static void recordEnvRead(String key) {
        recordKey(recordedEnvReads, key);
    }

    public static void recordSysPropRead(String key) {
        recordKey(recordedSysPropReads, key);
    }

    public static Set<String> snapshotRecordedReadsForTesting() {
        return Collections.unmodifiableSet(new LinkedHashSet<String>(recordedReads));
    }

    public static Set<String> snapshotRecordedDirEnumerationsForTesting() {
        return Collections.unmodifiableSet(new LinkedHashSet<String>(recordedDirEnumerations));
    }

    public static void clearRecordedStateForTesting() {
        recordedReads.clear();
        recordedReadEntries.clear();
        recordedDirEnumerations.clear();
        recordedEnvReads.clear();
        recordedSysPropReads.clear();
    }

    private static void recordKey(Set<String> keys, String key) {
        if (key != null && !key.isEmpty() && !System.getProperty(PROP_MANIFEST, "").isEmpty()) {
            ensureHookRegistered();
            keys.add(key);
        }
    }

    private static String processId() {
        try {
            String pid = java.lang.management.ManagementFactory.getRuntimeMXBean().getName().split("@", 2)[0];
            if (pid.matches("[0-9]+")) return pid;
        } catch (RuntimeException | LinkageError ignored) {
            // Management may be unavailable in a minimal runtime.
        }
        return Long.toUnsignedString(System.nanoTime());
    }

    private static File manifestFile(String path) {
        File file = new File(path);
        String name = file.getName();
        if (name.endsWith(".json")) name = name.substring(0, name.length() - 5);
        if (!TERMINAL_PID_SUFFIX.matcher(name).matches()) name += "-pid" + processId();
        return new File(file.getParentFile(), name + ".json");
    }

    private static void appendReads(StringBuilder sb, String field, Set<String> reads) {
        sb.append(",\n  ");
        appendJsonString(sb, field);
        sb.append(": [");
        boolean first = true;
        for (String read : new java.util.TreeSet<>(reads)) {
            if (!first) sb.append(", ");
            appendJsonString(sb, read);
            first = false;
        }
        sb.append(']');
    }

    private static void appendReadEntries(StringBuilder sb, Map<String, Boolean> entries) {
        sb.append(",\n  \"readEntries\": [");
        boolean first = true;
        for (Map.Entry<String, Boolean> entry : new java.util.TreeMap<>(entries).entrySet()) {
            if (!first) sb.append(", ");
            sb.append("{\"path\": ");
            appendJsonString(sb, entry.getKey());
            sb.append(", \"isDirectory\": ");
            sb.append(Boolean.TRUE.equals(entry.getValue()) ? "true" : "false");
            sb.append('}');
            first = false;
        }
        sb.append(']');
    }

    private static void writeManifestSafely() {
        String manifestPath = System.getProperty(PROP_MANIFEST);
        if (manifestPath == null || manifestPath.isEmpty()) {
            return;
        }
        String taskPath = System.getProperty(PROP_TASK_PATH, "");
        String invocationId = System.getProperty(PROP_INVOCATION_ID, "");
        StringBuilder sb = new StringBuilder(256);
        sb.append("{\n  \"taskPath\": ");
        appendJsonString(sb, taskPath);
        if (!invocationId.isEmpty()) {
            sb.append(",\n  \"invocationId\": ");
            appendJsonString(sb, invocationId);
        }
        appendReads(sb, "readFiles", recordedReads);
        appendReadEntries(sb, recordedReadEntries);
        appendReads(sb, "enumeratedDirs", recordedDirEnumerations);
        appendReads(sb, "readEnv", recordedEnvReads);
        appendReads(sb, "readSysProps", recordedSysPropReads);
        sb.append("\n}\n");

        File outFile = manifestFile(manifestPath);
        File parent = outFile.getParentFile();
        if (parent != null && !parent.exists()) {
            parent.mkdirs();
        }
        try (FileOutputStream fos = new FileOutputStream(outFile, false)) {
            fos.write(sb.toString().getBytes(StandardCharsets.UTF_8));
            fos.flush();
        } catch (IOException ignored) {
            // Best-effort flush on JVM exit
        }
    }

    private static void appendJsonString(StringBuilder sb, String value) {
        sb.append('"');
        for (int i = 0; i < value.length(); i++) {
            char ch = value.charAt(i);
            switch (ch) {
                case '\\':
                    sb.append("\\\\");
                    break;
                case '"':
                    sb.append("\\\"");
                    break;
                case '\b':
                    sb.append("\\b");
                    break;
                case '\f':
                    sb.append("\\f");
                    break;
                case '\n':
                    sb.append("\\n");
                    break;
                case '\r':
                    sb.append("\\r");
                    break;
                case '\t':
                    sb.append("\\t");
                    break;
                default:
                    if (ch < 0x20) {
                        String hex = Integer.toHexString(ch);
                        sb.append("\\u");
                        for (int p = hex.length(); p < 4; p++) {
                            sb.append('0');
                        }
                        sb.append(hex);
                    } else {
                        sb.append(ch);
                    }
                    break;
            }
        }
        sb.append('"');
    }

    private static boolean isWriteOnly(OpenOption... options) {
        if (options == null || options.length == 0) {
            return false;
        }
        boolean hasRead = false;
        boolean hasWriteOrAppend = false;
        for (OpenOption opt : options) {
            if (opt == StandardOpenOption.READ) {
                hasRead = true;
            } else if (opt == StandardOpenOption.WRITE || opt == StandardOpenOption.APPEND) {
                hasWriteOrAppend = true;
            }
        }
        return hasWriteOrAppend && !hasRead;
    }

    private static boolean isWriteOnly(Set<? extends OpenOption> options) {
        if (options == null || options.isEmpty()) {
            return false;
        }
        boolean hasRead = options.contains(StandardOpenOption.READ);
        boolean hasWriteOrAppend = options.contains(StandardOpenOption.WRITE)
            || options.contains(StandardOpenOption.APPEND);
        return hasWriteOrAppend && !hasRead;
    }

    private static boolean isWriteOnlyAccess(AccessMode... modes) {
        if (modes == null || modes.length == 0) {
            return false;
        }
        boolean hasWrite = false;
        boolean hasReadOrExecute = false;
        for (AccessMode mode : modes) {
            if (mode == AccessMode.WRITE) {
                hasWrite = true;
            } else if (mode == AccessMode.READ || mode == AccessMode.EXECUTE) {
                hasReadOrExecute = true;
            }
        }
        return hasWrite && !hasReadOrExecute;
    }

    private TracingFileSystem wrapFs(FileSystem fs) {
        if (fs == null) {
            return null;
        }
        if (fs instanceof TracingFileSystem) {
            return (TracingFileSystem) fs;
        }
        return wrappedFileSystems.computeIfAbsent(fs, TracingFileSystem::new);
    }

    private static Path unwrap(Path path) {
        if (path instanceof TracingPath) {
            return ((TracingPath) path).delegate;
        }
        return path;
    }

    private Path wrapPath(Path path) {
        if (path == null) {
            return null;
        }
        if (path instanceof TracingPath) {
            return path;
        }
        return new TracingPath(path, wrapFs(path.getFileSystem()));
    }

    @Override
    public String getScheme() {
        return delegate.getScheme();
    }

    @Override
    public FileSystem newFileSystem(URI uri, Map<String, ?> env) throws IOException {
        return wrapFs(delegate.newFileSystem(uri, env));
    }

    @Override
    public FileSystem getFileSystem(URI uri) {
        return wrapFs(delegate.getFileSystem(uri));
    }

    @Override
    public Path getPath(URI uri) {
        return wrapPath(delegate.getPath(uri));
    }

    @Override
    public FileSystem newFileSystem(Path path, Map<String, ?> env) throws IOException {
        return delegate.newFileSystem(unwrap(path), env);
    }

    @Override
    public InputStream newInputStream(Path path, OpenOption... options) throws IOException {
        if (!isWriteOnly(options)) {
            recordReadPath(path, !hasNoFollowLinks(options));
        }
        return delegate.newInputStream(unwrap(path), options);
    }

    @Override
    public OutputStream newOutputStream(Path path, OpenOption... options) throws IOException {
        return delegate.newOutputStream(unwrap(path), options);
    }

    @Override
    public FileChannel newFileChannel(
        Path path,
        Set<? extends OpenOption> options,
        FileAttribute<?>... attrs
    ) throws IOException {
        if (!isWriteOnly(options)) {
            recordReadPath(path, !hasNoFollowLinks(options));
        }
        return delegate.newFileChannel(unwrap(path), options, attrs);
    }

    @Override
    public AsynchronousFileChannel newAsynchronousFileChannel(
        Path path,
        Set<? extends OpenOption> options,
        ExecutorService executor,
        FileAttribute<?>... attrs
    ) throws IOException {
        if (!isWriteOnly(options)) {
            recordReadPath(path, !hasNoFollowLinks(options));
        }
        return delegate.newAsynchronousFileChannel(unwrap(path), options, executor, attrs);
    }

    @Override
    public SeekableByteChannel newByteChannel(
        Path path,
        Set<? extends OpenOption> options,
        FileAttribute<?>... attrs
    ) throws IOException {
        if (!isWriteOnly(options)) {
            recordReadPath(path, !hasNoFollowLinks(options));
        }
        return delegate.newByteChannel(unwrap(path), options, attrs);
    }

    @Override
    public DirectoryStream<Path> newDirectoryStream(
        Path dir,
        DirectoryStream.Filter<? super Path> filter
    ) throws IOException {
        DirectoryStream<Path> raw = delegate.newDirectoryStream(unwrap(dir), entry -> {
            if (filter == null) {
                return true;
            }
            return filter.accept(wrapPath(entry));
        });
        recordReadPath(dir);
        recordDirEnumerationPath(dir);
        return new DirectoryStream<Path>() {
            @Override
            public Iterator<Path> iterator() {
                Iterator<Path> it = raw.iterator();
                return new Iterator<Path>() {
                    @Override
                    public boolean hasNext() {
                        return it.hasNext();
                    }

                    @Override
                    public Path next() {
                        return wrapPath(it.next());
                    }
                };
            }

            @Override
            public void close() throws IOException {
                raw.close();
            }
        };
    }

    @Override
    public void createDirectory(Path dir, FileAttribute<?>... attrs) throws IOException {
        delegate.createDirectory(unwrap(dir), attrs);
    }

    @Override
    public void createSymbolicLink(Path link, Path target, FileAttribute<?>... attrs) throws IOException {
        delegate.createSymbolicLink(unwrap(link), unwrap(target), attrs);
    }

    @Override
    public void createLink(Path link, Path existing) throws IOException {
        delegate.createLink(unwrap(link), unwrap(existing));
    }

    @Override
    public void delete(Path path) throws IOException {
        delegate.delete(unwrap(path));
    }

    @Override
    public boolean deleteIfExists(Path path) throws IOException {
        return delegate.deleteIfExists(unwrap(path));
    }

    @Override
    public Path readSymbolicLink(Path link) throws IOException {
        Path target = delegate.readSymbolicLink(unwrap(link));
        recordReadPath(link, false);
        return wrapPath(target);
    }

    @Override
    public void copy(Path source, Path target, CopyOption... options) throws IOException {
        delegate.copy(unwrap(source), unwrap(target), options);
        recordReadPath(source, !hasNoFollowLinks(options));
    }

    @Override
    public void move(Path source, Path target, CopyOption... options) throws IOException {
        delegate.move(unwrap(source), unwrap(target), options);
    }

    @Override
    public boolean isSameFile(Path path, Path path2) throws IOException {
        Path u1 = unwrap(path);
        Path u2 = unwrap(path2);
        try {
            return delegate.isSameFile(u1, u2);
        } finally {
            if (u1 != null && u2 != null && !u1.equals(u2)
                && Objects.equals(u1.getFileSystem(), u2.getFileSystem())) {
                recordReadPath(path, true);
                recordReadPath(path2, true);
            }
        }
    }

    @Override
    public boolean isHidden(Path path) throws IOException {
        boolean hidden = delegate.isHidden(unwrap(path));
        recordReadPath(path);
        return hidden;
    }

    @Override
    public FileStore getFileStore(Path path) throws IOException {
        return delegate.getFileStore(unwrap(path));
    }

    @Override
    public void checkAccess(Path path, AccessMode... modes) throws IOException {
        try {
            delegate.checkAccess(unwrap(path), modes);
        } finally {
            if (!isWriteOnlyAccess(modes)) {
                recordReadPath(path);
            }
        }
    }

    private static boolean isAttributeViewReadMethod(String methodName) {
        if ("readAttributes".equals(methodName)
            || "getOwner".equals(methodName)
            || "getAcl".equals(methodName)
            || "list".equals(methodName)
            || "size".equals(methodName)
            || "read".equals(methodName)) {
            return true;
        }
        return false;
    }

    @SuppressWarnings("unchecked")
    private <V extends FileAttributeView> V wrapAttributeView(Path path, Class<V> type, V view, boolean followLinks) {
        if (view == null || type == null || !type.isInterface()) {
            return view;
        }
        LinkedHashSet<Class<?>> interfaces = new LinkedHashSet<>();
        if (Modifier.isPublic(type.getModifiers())) {
            interfaces.add(type);
        }
        Class<?>[] knownStandardViews = new Class<?>[] {
            BasicFileAttributeView.class,
            DosFileAttributeView.class,
            PosixFileAttributeView.class,
            FileOwnerAttributeView.class,
            AclFileAttributeView.class,
            UserDefinedFileAttributeView.class
        };
        for (Class<?> candidate : knownStandardViews) {
            if (candidate.isInstance(view)) {
                interfaces.add(candidate);
            }
        }
        if (interfaces.isEmpty()) {
            if (!Modifier.isPublic(type.getModifiers())) {
                interfaces.add(type);
            } else {
                return view;
            }
        }
        ClassLoader loader = Modifier.isPublic(type.getModifiers())
            ? RewindTaskIoFileSystemProvider.class.getClassLoader()
            : type.getClassLoader();
        try {
            InvocationHandler handler = new InvocationHandler() {
                @Override
                public Object invoke(Object proxy, Method method, Object[] args) throws Throwable {
                    try {
                        return method.invoke(view, args);
                    } catch (InvocationTargetException e) {
                        throw e.getCause();
                    } finally {
                        if (method.getDeclaringClass() != Object.class && isAttributeViewReadMethod(method.getName())) {
                            recordReadPath(path, followLinks);
                        }
                    }
                }
            };
            Object proxy = Proxy.newProxyInstance(loader, interfaces.toArray(new Class<?>[0]), handler);
            return (V) proxy;
        } catch (Throwable ignored) {
            return view;
        }
    }

    @Override
    public <V extends FileAttributeView> V getFileAttributeView(
        Path path,
        Class<V> type,
        LinkOption... options
    ) {
        V view = delegate.getFileAttributeView(unwrap(path), type, options);
        return wrapAttributeView(path, type, view, !hasNoFollowLinks(options));
    }

    @Override
    public <A extends BasicFileAttributes> A readAttributes(
        Path path,
        Class<A> type,
        LinkOption... options
    ) throws IOException {
        try {
            return delegate.readAttributes(unwrap(path), type, options);
        } finally {
            recordReadPath(path, !hasNoFollowLinks(options));
        }
    }

    @Override
    public Map<String, Object> readAttributes(
        Path path,
        String attributes,
        LinkOption... options
    ) throws IOException {
        try {
            return delegate.readAttributes(unwrap(path), attributes, options);
        } finally {
            recordReadPath(path, !hasNoFollowLinks(options));
        }
    }

    @Override
    public void setAttribute(
        Path path,
        String attribute,
        Object value,
        LinkOption... options
    ) throws IOException {
        delegate.setAttribute(unwrap(path), attribute, value, options);
    }

    private final class TracingFileSystem extends FileSystem {
        private final FileSystem delegateFs;

        TracingFileSystem(FileSystem delegateFs) {
            this.delegateFs = delegateFs;
        }

        void recordRead(Path p) {
            RewindTaskIoFileSystemProvider.this.recordReadPath(p);
        }

        void recordRead(Path p, boolean followLinks) {
            RewindTaskIoFileSystemProvider.this.recordReadPath(p, followLinks);
        }

        @Override
        public FileSystemProvider provider() {
            return RewindTaskIoFileSystemProvider.this;
        }

        @Override
        public void close() throws IOException {
            delegateFs.close();
        }

        @Override
        public boolean isOpen() {
            return delegateFs.isOpen();
        }

        @Override
        public boolean isReadOnly() {
            return delegateFs.isReadOnly();
        }

        @Override
        public String getSeparator() {
            return delegateFs.getSeparator();
        }

        @Override
        public Iterable<Path> getRootDirectories() {
            List<Path> wrapped = new ArrayList<>();
            for (Path p : delegateFs.getRootDirectories()) {
                wrapped.add(new TracingPath(p, this));
            }
            return wrapped;
        }

        @Override
        public Iterable<FileStore> getFileStores() {
            return delegateFs.getFileStores();
        }

        @Override
        public Set<String> supportedFileAttributeViews() {
            return delegateFs.supportedFileAttributeViews();
        }

        @Override
        public Path getPath(String first, String... more) {
            return new TracingPath(delegateFs.getPath(first, more), this);
        }

        @Override
        public PathMatcher getPathMatcher(String syntaxAndPattern) {
            PathMatcher pm = delegateFs.getPathMatcher(syntaxAndPattern);
            return path -> pm.matches(unwrap(path));
        }

        @Override
        public UserPrincipalLookupService getUserPrincipalLookupService() {
            return delegateFs.getUserPrincipalLookupService();
        }

        @Override
        public WatchService newWatchService() throws IOException {
            return delegateFs.newWatchService();
        }
    }

    private static final class TracingPath implements Path {
        final Path delegate;
        private final TracingFileSystem fs;

        TracingPath(Path delegate, TracingFileSystem fs) {
            this.delegate = delegate;
            this.fs = fs;
        }

        private Path wrapNullable(Path p) {
            return p == null ? null : new TracingPath(p, fs);
        }

        @Override
        public FileSystem getFileSystem() {
            return fs;
        }

        @Override
        public boolean isAbsolute() {
            return delegate.isAbsolute();
        }

        @Override
        public Path getRoot() {
            return wrapNullable(delegate.getRoot());
        }

        @Override
        public Path getFileName() {
            return wrapNullable(delegate.getFileName());
        }

        @Override
        public Path getParent() {
            return wrapNullable(delegate.getParent());
        }

        @Override
        public int getNameCount() {
            return delegate.getNameCount();
        }

        @Override
        public Path getName(int index) {
            return new TracingPath(delegate.getName(index), fs);
        }

        @Override
        public Path subpath(int beginIndex, int endIndex) {
            return new TracingPath(delegate.subpath(beginIndex, endIndex), fs);
        }

        @Override
        public boolean startsWith(Path other) {
            return delegate.startsWith(unwrap(other));
        }

        @Override
        public boolean startsWith(String other) {
            return delegate.startsWith(other);
        }

        @Override
        public boolean endsWith(Path other) {
            return delegate.endsWith(unwrap(other));
        }

        @Override
        public boolean endsWith(String other) {
            return delegate.endsWith(other);
        }

        @Override
        public Path normalize() {
            return new TracingPath(delegate.normalize(), fs);
        }

        @Override
        public Path resolve(Path other) {
            return new TracingPath(delegate.resolve(unwrap(other)), fs);
        }

        @Override
        public Path resolve(String other) {
            return new TracingPath(delegate.resolve(other), fs);
        }

        @Override
        public Path resolveSibling(Path other) {
            return new TracingPath(delegate.resolveSibling(unwrap(other)), fs);
        }

        @Override
        public Path resolveSibling(String other) {
            return new TracingPath(delegate.resolveSibling(other), fs);
        }

        @Override
        public Path relativize(Path other) {
            return new TracingPath(delegate.relativize(unwrap(other)), fs);
        }

        @Override
        public URI toUri() {
            return delegate.toUri();
        }

        @Override
        public Path toAbsolutePath() {
            return new TracingPath(delegate.toAbsolutePath(), fs);
        }

        @Override
        public Path toRealPath(LinkOption... options) throws IOException {
            Path real = delegate.toRealPath(options);
            if (fs != null) {
                fs.recordRead(delegate, false);
                if (real != null) {
                    fs.recordRead(real, false);
                }
            }
            return new TracingPath(real, fs);
        }

        @Override
        public File toFile() {
            if (fs == java.nio.file.FileSystems.getDefault()) {
                return new File(delegate.toString());
            }
            return delegate.toFile();
        }

        @Override
        public WatchKey register(
            WatchService watcher,
            WatchEvent.Kind<?>[] events,
            WatchEvent.Modifier... modifiers
        ) throws IOException {
            return delegate.register(watcher, events, modifiers);
        }

        @Override
        public WatchKey register(WatchService watcher, WatchEvent.Kind<?>... events) throws IOException {
            return delegate.register(watcher, events);
        }

        @Override
        public Iterator<Path> iterator() {
            Iterator<Path> it = delegate.iterator();
            return new Iterator<Path>() {
                @Override
                public boolean hasNext() {
                    return it.hasNext();
                }

                @Override
                public Path next() {
                    return new TracingPath(it.next(), fs);
                }
            };
        }

        @Override
        public int compareTo(Path other) {
            return delegate.compareTo(unwrap(other));
        }

        @Override
        public boolean equals(Object obj) {
            if (this == obj) {
                return true;
            }
            if (obj instanceof TracingPath) {
                return delegate.equals(((TracingPath) obj).delegate);
            }
            return false;
        }

        @Override
        public int hashCode() {
            return delegate.hashCode();
        }

        @Override
        public String toString() {
            return delegate.toString();
        }
    }
}
