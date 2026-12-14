package dev.rewind.agent;

import dev.rewind.rt.EventLog;
import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.EventLog.EventKind;
import dev.rewind.rt.RewindCollectionHooks;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindJniObserver;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindScheduler.FailureInfo;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import dev.rewind.rt.RewindScheduler.UnmanagedThreadPolicy;
import org.junit.ComparisonFailure;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;
import org.opentest4j.AssertionFailedError;

import javax.tools.JavaCompiler;
import javax.tools.StandardJavaFileManager;
import javax.tools.ToolProvider;
import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.IOException;
import java.io.OutputStreamWriter;
import java.lang.instrument.IllegalClassFormatException;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.net.URL;
import java.net.URLClassLoader;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Iterator;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Spliterator;
import java.util.concurrent.atomic.AtomicReference;
import java.util.function.Consumer;

import static org.junit.jupiter.api.Assertions.*;

/**
 * Regression tests for Track 1 P0/P1 hardening, assertion failure preservation,
 * early lifecycle / clinit failure tracking, and JNI boundary observation.
 */
class Track1HardeningAndLifecycleTest {

    private static void compileSources(Path classesDir, Map<String, String> sources, boolean includeTestClasspath)
            throws IOException {
        Files.createDirectories(classesDir);
        Path srcRoot = Files.createTempDirectory(classesDir.getParent(), "src-" + classesDir.getFileName() + "-");
        List<Path> files = new ArrayList<>();
        for (Map.Entry<String, String> entry : sources.entrySet()) {
            Path p = srcRoot.resolve(entry.getKey());
            Files.createDirectories(p.getParent());
            Files.writeString(p, entry.getValue(), StandardCharsets.UTF_8);
            files.add(p);
        }
        JavaCompiler compiler = ToolProvider.getSystemJavaCompiler();
        assertNotNull(compiler, "JDK JavaCompiler must be available");
        ByteArrayOutputStream errBuf = new ByteArrayOutputStream();
        try (StandardJavaFileManager fm = compiler.getStandardFileManager(null, null, StandardCharsets.UTF_8)) {
            Iterable<? extends javax.tools.JavaFileObject> units = fm.getJavaFileObjectsFromPaths(files);
            List<String> opts = new ArrayList<>();
            opts.add("--release");
            opts.add("11");
            opts.add("-g");
            if (includeTestClasspath) {
                opts.add("-cp");
                opts.add(System.getProperty("java.class.path"));
            }
            opts.add("-d");
            opts.add(classesDir.toAbsolutePath().toString());
            boolean ok = compiler.getTask(
                    new OutputStreamWriter(errBuf, StandardCharsets.UTF_8), fm, null, opts, null, units
            ).call();
            assertTrue(ok, "Compilation failed:\n" + errBuf.toString(StandardCharsets.UTF_8));
        }
    }

    private static final class TransformingDirClassLoader extends URLClassLoader {
        private final Path classesDir;
        private final RewindClassTransformer transformer;

        TransformingDirClassLoader(Path classesDir, ClassLoader parent) throws IOException {
            super(new URL[]{classesDir.toUri().toURL()}, parent);
            this.classesDir = classesDir;
            this.transformer = new RewindClassTransformer();
        }

        @Override
        protected Class<?> loadClass(String name, boolean resolve) throws ClassNotFoundException {
            synchronized (getClassLoadingLock(name)) {
                Class<?> existing = findLoadedClass(name);
                if (existing != null) {
                    return existing;
                }
                String rel = name.replace('.', '/') + ".class";
                Path classFile = classesDir.resolve(rel);
                if (Files.isRegularFile(classFile)) {
                    try {
                        byte[] raw = Files.readAllBytes(classFile);
                        byte[] transformed = transformWithProps(name.replace('.', '/'), raw);
                        byte[] finalBytes = transformed != null ? transformed : raw;
                        Class<?> cls = defineClass(name, finalBytes, 0, finalBytes.length);
                        if (resolve) {
                            resolveClass(cls);
                        }
                        return cls;
                    } catch (Throwable t) {
                        throw new ClassNotFoundException(name, t);
                    }
                }
                return super.loadClass(name, resolve);
            }
        }

        private byte[] transformWithProps(String internalName, byte[] raw)
                throws IllegalClassFormatException {
            String prevGran = System.getProperty("rewind.granularity");
            try {
                System.setProperty("rewind.granularity", "full");
                return transformer.transform(this, internalName, null, null, raw);
            } finally {
                if (prevGran == null) {
                    System.clearProperty("rewind.granularity");
                } else {
                    System.setProperty("rewind.granularity", prevGran);
                }
            }
        }
    }

    @Test
    void iterableNonCollectionClassesDoNotThrowIncompatibleClassChangeError(@TempDir Path dir)
            throws Exception {
        Path classesDir = dir.resolve("classes");
        Map<String, String> sources = new LinkedHashMap<>();
        sources.put("sample/FakeJsonNode.java",
                "package sample;\n"
                + "import java.util.ArrayList;\n"
                + "import java.util.Arrays;\n"
                + "import java.util.Iterator;\n"
                + "import java.util.List;\n"
                + "import java.util.Spliterator;\n"
                + "import java.util.function.Consumer;\n"
                + "public class FakeJsonNode implements Iterable<Object> {\n"
                + "    private final List<Object> items;\n"
                + "    public FakeJsonNode(Object... items) {\n"
                + "        this.items = new ArrayList<>(Arrays.asList(items));\n"
                + "    }\n"
                + "    public int size() { return items.size(); }\n"
                + "    public boolean isEmpty() { return items.isEmpty(); }\n"
                + "    public Object get(int index) { return items.get(index); }\n"
                + "    @Override public boolean equals(Object o) {\n"
                + "        if (this == o) return true;\n"
                + "        if (!(o instanceof FakeJsonNode)) return false;\n"
                + "        return items.equals(((FakeJsonNode) o).items);\n"
                + "    }\n"
                + "    @Override public int hashCode() { return items.hashCode(); }\n"
                + "    @Override public Iterator<Object> iterator() { return items.iterator(); }\n"
                + "    @Override public void forEach(Consumer<? super Object> action) { items.forEach(action); }\n"
                + "    @Override public Spliterator<Object> spliterator() { return items.spliterator(); }\n"
                + "}\n");
        sources.put("sample/FakeByteString.java",
                "package sample;\n"
                + "import java.util.Iterator;\n"
                + "import java.util.NoSuchElementException;\n"
                + "public class FakeByteString implements Iterable<Byte> {\n"
                + "    private final byte[] bytes;\n"
                + "    public FakeByteString(byte... bytes) { this.bytes = bytes.clone(); }\n"
                + "    public int size() { return bytes.length; }\n"
                + "    public boolean isEmpty() { return bytes.length == 0; }\n"
                + "    public byte[] toArray() { return bytes.clone(); }\n"
                + "    @Override public Iterator<Byte> iterator() {\n"
                + "        return new Iterator<Byte>() {\n"
                + "            private int idx = 0;\n"
                + "            @Override public boolean hasNext() { return idx < bytes.length; }\n"
                + "            @Override public Byte next() {\n"
                + "                if (!hasNext()) throw new NoSuchElementException();\n"
                + "                return Byte.valueOf(bytes[idx++]);\n"
                + "            }\n"
                + "        };\n"
                + "    }\n"
                + "}\n");
        sources.put("sample/NonCollectionIterableCaller.java",
                "package sample;\n"
                + "import java.util.ArrayList;\n"
                + "import java.util.Iterator;\n"
                + "import java.util.List;\n"
                + "import java.util.Spliterator;\n"
                + "public class NonCollectionIterableCaller {\n"
                + "    public static List<Object> exercise() {\n"
                + "        FakeJsonNode node = new FakeJsonNode(\"a\", \"b\", \"c\");\n"
                + "        FakeJsonNode same = new FakeJsonNode(\"a\", \"b\", \"c\");\n"
                + "        FakeByteString bs = new FakeByteString((byte) 10, (byte) 20);\n"
                + "        int nodeSize = node.size();\n"
                + "        boolean nodeEmpty = node.isEmpty();\n"
                + "        Object first = node.get(0);\n"
                + "        boolean eq = node.equals(same);\n"
                + "        int hash = node.hashCode();\n"
                + "        List<Object> iterCollected = new ArrayList<>();\n"
                + "        Iterator<Object> it = node.iterator();\n"
                + "        while (it.hasNext()) iterCollected.add(it.next());\n"
                + "        List<Object> forEachCollected = new ArrayList<>();\n"
                + "        node.forEach(forEachCollected::add);\n"
                + "        List<Object> splitCollected = new ArrayList<>();\n"
                + "        Spliterator<Object> sp = node.spliterator();\n"
                + "        sp.forEachRemaining(splitCollected::add);\n"
                + "        Iterable<Object> ifaceNode = node;\n"
                + "        List<Object> ifaceForLoop = new ArrayList<>();\n"
                + "        for (Object x : ifaceNode) ifaceForLoop.add(x);\n"
                + "        int bsSize = bs.size();\n"
                + "        boolean bsEmpty = bs.isEmpty();\n"
                + "        byte[] bsArr = bs.toArray();\n"
                + "        List<Byte> bsIter = new ArrayList<>();\n"
                + "        for (Byte b : bs) bsIter.add(b);\n"
                + "        List<Object> out = new ArrayList<>();\n"
                + "        out.add(nodeSize);\n"
                + "        out.add(nodeEmpty);\n"
                + "        out.add(first);\n"
                + "        out.add(eq);\n"
                + "        out.add(hash == same.hashCode());\n"
                + "        out.add(iterCollected);\n"
                + "        out.add(forEachCollected);\n"
                + "        out.add(splitCollected);\n"
                + "        out.add(ifaceForLoop);\n"
                + "        out.add(bsSize);\n"
                + "        out.add(bsEmpty);\n"
                + "        out.add(bsArr.length);\n"
                + "        out.add(bsIter);\n"
                + "        return out;\n"
                + "    }\n"
                + "    public static Iterable<Object> newNode() { return new FakeJsonNode(\"x\", \"y\"); }\n"
                + "    public static Iterable<Byte> newBytes() { return new FakeByteString((byte) 1, (byte) 2); }\n"
                + "}\n");
        compileSources(classesDir, sources, false);

        for (boolean shuffle : new boolean[]{false, true}) {
            try (TransformingDirClassLoader loader = new TransformingDirClassLoader(
                    classesDir, Track1HardeningAndLifecycleTest.class.getClassLoader())) {
                Class<?> callerCls = loader.loadClass("sample.NonCollectionIterableCaller");
                SessionConfig cfg = new SessionConfig();
                cfg.runDir = dir.resolve("run-shuffle-" + shuffle);
                cfg.seed = 42L;
                cfg.collectionShuffle = shuffle;
                RewindScheduler sched = RewindScheduler.startSession(cfg);
                Throwable err = null;
                try {
                    @SuppressWarnings("unchecked")
                    List<Object> out = (List<Object>) callerCls.getMethod("exercise").invoke(null);
                    assertEquals(3, out.get(0));
                    assertEquals(Boolean.FALSE, out.get(1));
                    assertEquals("a", out.get(2));
                    assertEquals(Boolean.TRUE, out.get(3));
                    assertEquals(Boolean.TRUE, out.get(4));
                    assertEquals(Arrays.asList("a", "b", "c"), out.get(5));
                    assertEquals(Arrays.asList("a", "b", "c"), out.get(6));
                    assertEquals(Arrays.asList("a", "b", "c"), out.get(7));
                    assertEquals(Arrays.asList("a", "b", "c"), out.get(8));
                    assertEquals(2, out.get(9));
                    assertEquals(Boolean.FALSE, out.get(10));
                    assertEquals(2, out.get(11));
                    assertEquals(Arrays.asList((byte) 10, (byte) 20), out.get(12));

                    @SuppressWarnings("unchecked")
                    Iterable<Object> node = (Iterable<Object>) callerCls.getMethod("newNode").invoke(null);
                    @SuppressWarnings("unchecked")
                    Iterable<Byte> bytes = (Iterable<Byte>) callerCls.getMethod("newBytes").invoke(null);

                    List<Object> viaHookIter = new ArrayList<>();
                    Iterator<Object> itHook = RewindCollectionHooks.iterableIterator(node, "Test.java", 1);
                    while (itHook.hasNext()) {
                        viaHookIter.add(itHook.next());
                    }
                    assertEquals(Arrays.asList("x", "y"), viaHookIter);

                    List<Object> viaHookForEach = new ArrayList<>();
                    RewindCollectionHooks.iterableForEach(node, (Consumer<Object>) viaHookForEach::add, "Test.java", 2);
                    assertEquals(Arrays.asList("x", "y"), viaHookForEach);

                    List<Object> viaHookSplit = new ArrayList<>();
                    Spliterator<Object> spHook = RewindCollectionHooks.iterableSpliterator(node, "Test.java", 3);
                    spHook.forEachRemaining(viaHookSplit::add);
                    assertEquals(Arrays.asList("x", "y"), viaHookSplit);

                    List<Object> viaObjIter = new ArrayList<>();
                    Iterator<?> objIt = RewindCollectionHooks.iterableIteratorObj(bytes, "Test.java", 4);
                    while (objIt.hasNext()) {
                        viaObjIter.add(objIt.next());
                    }
                    assertEquals(Arrays.asList((byte) 1, (byte) 2), viaObjIter);
                } catch (Throwable t) {
                    err = (t instanceof InvocationTargetException && t.getCause() != null) ? t.getCause() : t;
                    throw new RuntimeException(err);
                } finally {
                    SessionResult res = sched.endSession(err);
                    assertEquals("pass", res.status);
                }
            }
        }
    }

    @Test
    void aqsSubclassTransformationDoesNotCauseClassCircularityError(@TempDir Path dir) throws Exception {
        Path classesDir = dir.resolve("aqs-classes");
        Map<String, String> sources = new LinkedHashMap<>();
        sources.put("sample/SimpleAqsMutex.java",
                "package sample;\n"
                + "import java.util.concurrent.locks.AbstractQueuedSynchronizer;\n"
                + "public class SimpleAqsMutex extends AbstractQueuedSynchronizer {\n"
                + "    @Override protected boolean tryAcquire(int arg) {\n"
                + "        if (compareAndSetState(0, 1)) {\n"
                + "            setExclusiveOwnerThread(Thread.currentThread());\n"
                + "            return true;\n"
                + "        }\n"
                + "        return false;\n"
                + "    }\n"
                + "    @Override protected boolean tryRelease(int arg) {\n"
                + "        setExclusiveOwnerThread(null);\n"
                + "        setState(0);\n"
                + "        return true;\n"
                + "    }\n"
                + "    @Override protected boolean isHeldExclusively() { return getState() == 1; }\n"
                + "    public void lock() { acquire(1); }\n"
                + "    public void unlock() { release(1); }\n"
                + "    public boolean isLocked() { return isHeldExclusively(); }\n"
                + "}\n");
        sources.put("sample/DerivedAqsMutex.java",
                "package sample;\n"
                + "public class DerivedAqsMutex extends SimpleAqsMutex {\n"
                + "}\n");
        sources.put("sample/AqsCaller.java",
                "package sample;\n"
                + "public class AqsCaller {\n"
                + "    public static boolean exercise() {\n"
                + "        SimpleAqsMutex direct = new SimpleAqsMutex();\n"
                + "        direct.lock();\n"
                + "        boolean held1 = direct.isLocked();\n"
                + "        direct.unlock();\n"
                + "        boolean heldAfter1 = direct.isLocked();\n"
                + "        DerivedAqsMutex derived = new DerivedAqsMutex();\n"
                + "        derived.lock();\n"
                + "        boolean held2 = derived.isLocked();\n"
                + "        derived.unlock();\n"
                + "        return held1 && !heldAfter1 && held2 && !derived.isLocked();\n"
                + "    }\n"
                + "}\n");
        compileSources(classesDir, sources, false);

        try (TransformingDirClassLoader loader = new TransformingDirClassLoader(
                classesDir, Track1HardeningAndLifecycleTest.class.getClassLoader())) {
            RewindClassTransformer transformer = new RewindClassTransformer();
            byte[] directBytes = Files.readAllBytes(classesDir.resolve("sample/SimpleAqsMutex.class"));
            byte[] derivedBytes = Files.readAllBytes(classesDir.resolve("sample/DerivedAqsMutex.class"));

            // F-JVMSEM-09: AQS subclasses are instrumented (their acquire/release call sites must reach the
            // scheduler); transforming them must still not recurse into class loading (ClassCircularityError).
            assertNotNull(transformer.transform(loader, "sample/SimpleAqsMutex", null, null, directBytes),
                    "Direct AQS subclass must be transformed without ClassCircularityError");
            assertNotNull(transformer.transform(loader, "sample/DerivedAqsMutex", null, null, derivedBytes),
                    "Indirect AQS subclass must be transformed without ClassCircularityError");

            Class<?> callerCls = loader.loadClass("sample.AqsCaller");
            SessionConfig cfg = new SessionConfig();
            cfg.runDir = dir.resolve("aqs-run");
            cfg.seed = 11L;
            RewindScheduler sched = RewindScheduler.startSession(cfg);
            Throwable err = null;
            try {
                boolean ok = (Boolean) callerCls.getMethod("exercise").invoke(null);
                assertTrue(ok);
            } catch (Throwable t) {
                err = (t instanceof InvocationTargetException && t.getCause() != null) ? t.getCause() : t;
                throw new RuntimeException(err);
            } finally {
                SessionResult res = sched.endSession(err);
                assertEquals("pass", res.status);
            }
        }
    }

    @Test
    void byteBuddyProcessReaperAndAttachThreadsAllowedUnderFailPolicy(@TempDir Path dir) throws Exception {
        Method isInternalMethod = RewindScheduler.class.getDeclaredMethod("isJvmInternalThread", String.class);
        isInternalMethod.setAccessible(true);
        assertTrue((Boolean) isInternalMethod.invoke(null, "process reaper"));
        assertTrue((Boolean) isInternalMethod.invoke(null, "process reaper (pid 12345)"));
        assertTrue((Boolean) isInternalMethod.invoke(null, "ByteBuddyAgent"));
        assertTrue((Boolean) isInternalMethod.invoke(null, "ByteBuddy-1"));
        assertTrue((Boolean) isInternalMethod.invoke(null, "byte-buddy-agent"));
        assertTrue((Boolean) isInternalMethod.invoke(null, "Attach Listener"));
        assertTrue((Boolean) isInternalMethod.invoke(null, "Signal Dispatcher"));
        assertFalse((Boolean) isInternalMethod.invoke(null, "user-worker-1"));

        // Uncorroborated plain Threads merely named "process reaper" or "ByteBuddy-installer"
        // must NOT bypass UnmanagedThreadPolicy.FAIL by name alone (Wave J J-JVM-02).
        Object targetObj = new Object();
        for (String spoofName : new String[]{"process reaper", "ByteBuddy-installer"}) {
            SessionConfig spoofCfg = new SessionConfig();
            spoofCfg.runDir = dir.resolve("spoof-" + spoofName.replace(' ', '_'));
            spoofCfg.seed = 19L;
            spoofCfg.unmanagedPolicy = UnmanagedThreadPolicy.FAIL;
            spoofCfg.failOnUnmanaged = true;
            RewindScheduler spoofSched = RewindScheduler.startSession(spoofCfg);
            Throwable spoofErr = null;
            AtomicReference<Throwable> spoofThreadErr = new AtomicReference<>();
            try {
                Thread spoof = new Thread(() -> {
                    try {
                        RewindHooks.onFieldAccess(targetObj, "sample/Dummy", "field", false, false, "Dummy.java", 10);
                    } catch (Throwable t) {
                        spoofThreadErr.compareAndSet(null, t);
                    }
                }, spoofName);
                spoof.start();
                spoof.join(5000L);
                assertFalse(spoof.isAlive());
                assertNotNull(spoofThreadErr.get(),
                        "Uncorroborated thread named " + spoofName + " must fail under UnmanagedThreadPolicy.FAIL");
            } catch (Throwable t) {
                spoofErr = t;
                throw t;
            } finally {
                SessionResult spoofRes = spoofSched.endSession(spoofErr);
                assertEquals("unmanaged_error", spoofRes.status);
                assertTrue(spoofRes.hadUnmanaged);
            }
        }

        // Explicitly registered runtime-internal threads remain allowed under UnmanagedThreadPolicy.FAIL.
        SessionConfig cfg = new SessionConfig();
        cfg.runDir = dir.resolve("internal-threads-fail-policy");
        cfg.seed = 19L;
        cfg.unmanagedPolicy = UnmanagedThreadPolicy.FAIL;
        cfg.failOnUnmanaged = true;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        AtomicReference<Throwable> threadErr = new AtomicReference<>();
        try {
            Thread reaper = new Thread(() -> {
                try {
                    RewindHooks.onFieldAccess(targetObj, "sample/Dummy", "field", false, false, "Dummy.java", 10);
                    RewindScheduler active = RewindScheduler.current();
                    if (active != null) {
                        active.onFieldAccess(targetObj, "sample/Dummy", "field", true, false, "Dummy.java:11");
                    }
                } catch (Throwable t) {
                    threadErr.compareAndSet(null, t);
                }
            }, "process reaper");
            RewindScheduler.registerRuntimeInternalThread(reaper);

            Thread byteBuddy = new Thread(() -> {
                try {
                    RewindHooks.onFieldAccess(targetObj, "sample/Dummy", "field", false, false, "Dummy.java", 20);
                    RewindScheduler active = RewindScheduler.current();
                    if (active != null) {
                        active.onFieldAccess(targetObj, "sample/Dummy", "field", true, false, "Dummy.java:21");
                    }
                } catch (Throwable t) {
                    threadErr.compareAndSet(null, t);
                }
            }, "ByteBuddy-installer");
            RewindScheduler.registerRuntimeInternalThread(byteBuddy);

            reaper.start();
            byteBuddy.start();
            reaper.join(5000L);
            byteBuddy.join(5000L);
            assertFalse(reaper.isAlive());
            assertFalse(byteBuddy.isAlive());
            assertNull(threadErr.get(), "Registered internal threads must not abort under UnmanagedThreadPolicy.FAIL");
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status);
            assertFalse(res.hadUnmanaged);
            assertEquals(0, res.unmanagedThreadsObserved);
        }
    }

    @Test
    void assertionFailuresPreservedWithEventsAndStageFlagsAcrossFrameworks(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("framework-targets");
        Map<String, String> sources = new LinkedHashMap<>();
        sources.put("sample/FailingJUnit5Target.java",
                "package sample;\n"
                + "import org.junit.jupiter.api.Assertions;\n"
                + "import org.junit.jupiter.api.Test;\n"
                + "public class FailingJUnit5Target {\n"
                + "    @Test\n"
                + "    public void failsAssertion() {\n"
                + "        Assertions.assertEquals(1, 2, \"junit5 assertion boom\");\n"
                + "    }\n"
                + "}\n");
        sources.put("sample/FailingJUnit4Target.java",
                "package sample;\n"
                + "import org.junit.Assert;\n"
                + "import org.junit.Test;\n"
                + "public class FailingJUnit4Target {\n"
                + "    @Test\n"
                + "    public void failsAssertion() {\n"
                + "        Assert.assertEquals(\"junit4 assertion boom\", 1, 2);\n"
                + "    }\n"
                + "}\n");
        sources.put("sample/FailingTestNGTarget.java",
                "package sample;\n"
                + "import org.testng.Assert;\n"
                + "import org.testng.annotations.Test;\n"
                + "public class FailingTestNGTarget {\n"
                + "    @Test\n"
                + "    public void failsAssertion() {\n"
                + "        Assert.assertEquals(1, 2, \"testng assertion boom\");\n"
                + "    }\n"
                + "}\n");
        compileSources(classesDir, sources, true);

        try (URLClassLoader loader = new URLClassLoader(
                new URL[]{classesDir.toUri().toURL()},
                Track1HardeningAndLifecycleTest.class.getClassLoader())) {
            verifyFrameworkAssertionFailure(
                    dir.resolve("junit5"),
                    loader.loadClass("sample.FailingJUnit5Target"),
                    "junit5 assertion boom",
                    "junit5"
            );
            verifyFrameworkAssertionFailure(
                    dir.resolve("junit4"),
                    loader.loadClass("sample.FailingJUnit4Target"),
                    "junit4 assertion boom",
                    "junit4"
            );
            verifyFrameworkAssertionFailure(
                    dir.resolve("testng"),
                    loader.loadClass("sample.FailingTestNGTarget"),
                    "testng assertion boom",
                    "testng"
            );
        }

        Method isAssertMethod = RewindScheduler.class.getDeclaredMethod("isAssertionThrowable", Throwable.class);
        isAssertMethod.setAccessible(true);
        assertTrue((Boolean) isAssertMethod.invoke(null, new AssertionError("plain")));
        assertTrue((Boolean) isAssertMethod.invoke(null, new AssertionFailedError("opentest4j")));
        assertTrue((Boolean) isAssertMethod.invoke(null, new junit.framework.AssertionFailedError("junit3")));
        assertTrue((Boolean) isAssertMethod.invoke(null, new ComparisonFailure("cmp", "a", "b")));
        assertTrue((Boolean) isAssertMethod.invoke(null, new AssertionFailedError("sub") {}));
        assertFalse((Boolean) isAssertMethod.invoke(null, new IllegalStateException("not an assertion")));

        Method failureFromThrowableMethod = RewindScheduler.class.getDeclaredMethod(
                "failureFromThrowable", Throwable.class);
        failureFromThrowableMethod.setAccessible(true);
        SessionConfig cfg = new SessionConfig();
        cfg.runDir = dir.resolve("failure-classify");
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        try {
            FailureInfo f1 = (FailureInfo) failureFromThrowableMethod.invoke(sched, new AssertionError("ae"));
            assertEquals("assertion", f1.kind);
            FailureInfo f2 = (FailureInfo) failureFromThrowableMethod.invoke(sched, new AssertionFailedError("afe"));
            assertEquals("assertion", f2.kind);
        } finally {
            sched.endSession(null);
        }
    }

    private static void verifyFrameworkAssertionFailure(
            Path runDir, Class<?> targetClass, String expectedMsg, String framework) throws Throwable {
        SessionConfig cfg = new SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = 101L;
        cfg.passFast = true;
        cfg.targetName = targetClass.getName();
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable failure = null;
        try {
            if ("junit5".equals(framework)) {
                JUnitPlatformInvoker.tryRun(targetClass, "failsAssertion");
            } else if ("junit4".equals(framework)) {
                JUnit4Invoker.tryRun(targetClass, "failsAssertion");
            } else {
                TestNGInvoker.tryRun(targetClass, "failsAssertion");
            }
            fail("Expected assertion failure from " + framework);
        } catch (Throwable t) {
            failure = t;
        }
        SessionResult res = sched.endSession(failure);
        assertEquals("fail", res.status, framework);
        assertEquals(1, res.exitCode, framework);
        assertTrue(res.targetReached, framework + " targetReached");
        assertTrue(res.targetEntry, framework + " targetEntry");
        assertTrue(res.assertionEntry, framework + " assertionEntry");
        assertTrue(res.validCompletion, framework + " validCompletion");
        assertNotNull(res.failure, framework + " failure");
        assertEquals("assertion", res.failure.kind, framework + " failure.kind");
        assertNotNull(res.failureClass, framework + " failureClass");
        assertTrue(res.failureClass.contains("Assertion"), framework + " failureClass=" + res.failureClass);
        assertNotNull(res.failureMessage, framework + " failureMessage");
        assertTrue(res.failureMessage.contains(expectedMsg), framework + " failureMessage=" + res.failureMessage);
        assertNotNull(res.stackTrace, framework + " stackTrace");
        assertFalse(res.stackTrace.isEmpty(), framework + " stackTrace non-empty");

        String workerJson = RewindScheduler.formatWorkerResultJson(res);
        assertTrue(workerJson.contains("\"assertionEntry\":true"), workerJson);
        assertTrue(workerJson.contains("\"validCompletion\":true"), workerJson);
        assertTrue(workerJson.contains("\"targetEntry\":true"), workerJson);
        assertTrue(workerJson.contains("\"failureClass\":"), workerJson);
        assertTrue(workerJson.contains("\"failureMessage\":"), workerJson);
        assertTrue(workerJson.contains("\"stackTrace\":"), workerJson);

        Path eventsPath = runDir.resolve("events.jsonl");
        assertTrue(Files.isRegularFile(eventsPath), "events.jsonl must be materialized even with passFast=true");
        List<CanonicalEvent> events = EventLog.readAll(eventsPath);
        assertTrue(events.stream().anyMatch(e -> "TARGET_START".equals(e.op)), framework + " TARGET_START");
        assertTrue(events.stream().anyMatch(e -> "ASSERTION_ENTRY".equals(e.op)), framework + " ASSERTION_ENTRY");
        assertTrue(events.stream().anyMatch(e -> "TARGET_END".equals(e.op)), framework + " TARGET_END");
        assertTrue(events.stream().anyMatch(e -> e.kind == EventKind.RUN_END), framework + " RUN_END");
    }

    @Test
    void earlyLifecycleAndClassInitFailureCapturesFirstBlockerAndEvents(@TempDir Path dir) throws Exception {
        Path classesDir = dir.resolve("clinit-classes");
        Map<String, String> sources = new LinkedHashMap<>();
        sources.put("sample/ClinitBoomTarget.java",
                "package sample;\n"
                + "public class ClinitBoomTarget {\n"
                + "    static {\n"
                + "        if (true) throw new RuntimeException(\"clinit boom\");\n"
                + "    }\n"
                + "    public static void main(String[] args) {}\n"
                + "}\n");
        compileSources(classesDir, sources, false);

        Path clinitRunDir = dir.resolve("clinit-run");
        SessionConfig clinitCfg = new SessionConfig();
        clinitCfg.runDir = clinitRunDir;
        clinitCfg.seed = 23L;
        clinitCfg.passFast = true;
        RewindScheduler clinitSched = RewindScheduler.startSession(clinitCfg);
        ClassLoader prevTccl = Thread.currentThread().getContextClassLoader();
        Throwable failure = null;
        try (URLClassLoader cl = new URLClassLoader(new URL[]{classesDir.toUri().toURL()}, prevTccl)) {
            Thread.currentThread().setContextClassLoader(cl);
            try {
                RewindRunner.runTarget("sample.ClinitBoomTarget", "junit");
                fail("Expected ExceptionInInitializerError");
            } catch (Throwable t) {
                failure = t;
            }
        } finally {
            Thread.currentThread().setContextClassLoader(prevTccl);
        }
        assertInstanceOf(ExceptionInInitializerError.class, failure);

        SessionResult clinitResult = clinitSched.endSession(failure);
        assertFalse(clinitResult.targetReached);
        assertFalse(clinitResult.validCompletion);
        assertNotNull(clinitResult.firstBlocker);
        assertEquals("class_init", clinitResult.firstBlocker.phase);
        assertNotNull(clinitResult.firstBlocker.exceptionType);
        assertTrue(clinitResult.firstBlocker.exceptionType.contains("ExceptionInInitializerError"));

        String workerJson = RewindScheduler.formatWorkerResultJson(clinitResult);
        assertTrue(workerJson.contains("\"firstBlocker\":{"), workerJson);

        List<CanonicalEvent> events = EventLog.readAll(clinitRunDir.resolve("events.jsonl"));
        assertTrue(events.stream().anyMatch(e -> "TARGET_LAUNCH".equals(e.op)));
        assertTrue(events.stream().anyMatch(e -> "CLASS_INIT_START".equals(e.op)));
        assertTrue(events.stream().anyMatch(e -> "CLASS_INIT_FAIL".equals(e.op)));
        assertTrue(events.stream().anyMatch(e -> "FIRST_BLOCKER".equals(e.op)));
        assertTrue(events.stream().anyMatch(e -> e.kind == EventKind.RUN_END));

        Path emergencyDir = dir.resolve("emergency-run");
        Path workerResultPath = emergencyDir.resolve(".worker_result.json");
        SessionConfig emCfg = new SessionConfig();
        emCfg.runDir = emergencyDir;
        emCfg.workerResultPath = workerResultPath;
        emCfg.seed = 29L;
        emCfg.passFast = true;
        RewindScheduler emSched = RewindScheduler.startSession(emCfg);
        try {
            emSched.markTargetLaunch("sample.PrematureExitTarget");
            emSched.emergencyShutdownFlush(new RuntimeException("premature exit"));

            assertTrue(Files.isRegularFile(workerResultPath),
                    "emergencyShutdownFlush must write .worker_result.json without endSession");
            Path emergencyEventsPath = emergencyDir.resolve("events.jsonl");
            assertTrue(Files.isRegularFile(emergencyEventsPath),
                    "emergencyShutdownFlush must materialize events.jsonl without endSession");

            String emJson = Files.readString(workerResultPath, StandardCharsets.UTF_8);
            assertTrue(emJson.contains("\"validCompletion\":false"), emJson);
            assertTrue(emJson.contains("\"firstBlocker\":{"), emJson);
            assertTrue(emJson.contains("premature exit"), emJson);

            List<CanonicalEvent> emEvents = EventLog.readAll(emergencyEventsPath);
            assertTrue(emEvents.stream().anyMatch(e -> "TARGET_LAUNCH".equals(e.op)));
            assertTrue(emEvents.stream().anyMatch(e -> e.kind == EventKind.RUN_END));
        } finally {
            emSched.endSession(null);
        }
    }

    @Test
    void jniObserverCapturesBoundariesAndWritesJson(@TempDir Path dir) throws Exception {
        Path classesDir = dir.resolve("jni-classes");
        Map<String, String> sources = new LinkedHashMap<>();
        sources.put("sample/JniBoundarySample.java",
                "package sample;\n"
                + "import java.io.FileDescriptor;\n"
                + "import java.net.Socket;\n"
                + "public class JniBoundarySample {\n"
                + "    public native void dummyNative();\n"
                + "    public static void exercise() throws Exception {\n"
                + "        new ProcessBuilder(\"true\").command();\n"
                + "        FileDescriptor.in.valid();\n"
                + "        try (Socket sock = new Socket()) {\n"
                + "            sock.isConnected();\n"
                + "        }\n"
                + "        try {\n"
                + "            System.loadLibrary(\"rewind_dummy_test_lib\");\n"
                + "        } catch (UnsatisfiedLinkError ignored) {}\n"
                + "        try {\n"
                + "            new JniBoundarySample().dummyNative();\n"
                + "        } catch (UnsatisfiedLinkError ignored) {}\n"
                + "    }\n"
                + "}\n");
        compileSources(classesDir, sources, false);

        RewindJniObserver.setEnabledForTest(Boolean.TRUE);
        try (TransformingDirClassLoader loader = new TransformingDirClassLoader(
                classesDir, Track1HardeningAndLifecycleTest.class.getClassLoader())) {
            Class<?> sampleCls = loader.loadClass("sample.JniBoundarySample");
            Path runDir = dir.resolve("jni-run");
            SessionConfig cfg = new SessionConfig();
            cfg.runDir = runDir;
            cfg.seed = 37L;
            RewindScheduler sched = RewindScheduler.startSession(cfg);
            Throwable err = null;
            try {
                sampleCls.getMethod("exercise").invoke(null);
            } catch (Throwable t) {
                err = (t instanceof InvocationTargetException && t.getCause() != null) ? t.getCause() : t;
                throw new RuntimeException(err);
            } finally {
                SessionResult res = sched.endSession(err);
                assertEquals("pass", res.status);
            }

            Path obsPath = runDir.resolve("jni-observations.json");
            assertTrue(Files.isRegularFile(obsPath), "jni-observations.json must exist");
            String json = Files.readString(obsPath, StandardCharsets.UTF_8);
            assertTrue(json.contains("\"schemaVersion\": \"rewind-jni-observations/v1\""), json);
            assertTrue(json.contains("\"declaredNativeMethods\""), json);
            assertTrue(json.contains("sample/JniBoundarySample#dummyNative()V"), json);
            assertTrue(json.contains("\"nativeCalls\""), json);
            assertTrue(json.contains("\"category\": \"process\""), json);
            assertTrue(json.contains("\"category\": \"file_descriptor\""), json);
            assertTrue(json.contains("\"category\": \"socket\""), json);
            assertTrue(json.contains("\"category\": \"user_native\""), json);
            assertTrue(json.contains("\"loadedLibraries\""), json);
            assertTrue(json.contains("rewind_dummy_test_lib"), json);
            assertTrue(json.contains("\"summary\""), json);
        } finally {
            RewindJniObserver.setEnabledForTest(null);
        }
    }

    @Test
    void jniObserverHonorsJniObserveOutAndSkipsRegistrationWhenDisabled(@TempDir Path dir) throws Exception {
        String prevOut = System.getProperty("rewind.jniObserveOut");
        RewindJniObserver.setEnabledForTest(Boolean.TRUE);
        RewindJniObserver.resetForSession();
        try {
            Path customOut = dir.resolve("nested/custom/jni-out.json");
            Path unusedRunDir = dir.resolve("unused-run-dir");
            System.setProperty("rewind.jniObserveOut", "  " + customOut.toAbsolutePath() + "  ");
            RewindJniObserver.onNativeBoundary(
                    "socket", "java/net/Socket", "connect", "()V", "JniOutTest.java:10");

            RewindJniObserver.writeObservationsIfEnabled(unusedRunDir);

            assertTrue(Files.isRegularFile(customOut), "Expected output at -Drewind.jniObserveOut");
            assertFalse(Files.exists(unusedRunDir.resolve("jni-observations.json")),
                    "Should not write to runDir when rewind.jniObserveOut is set");
            String json = Files.readString(customOut, StandardCharsets.UTF_8);
            assertTrue(json.contains("\"schemaVersion\": \"rewind-jni-observations/v1\""), json);
            assertTrue(json.contains("java/net/Socket"), json);

            Files.deleteIfExists(customOut);
            RewindJniObserver.writeObservationsIfEnabled(null);
            assertTrue(Files.isRegularFile(customOut),
                    "Should write to -Drewind.jniObserveOut even when runDir is null");
        } finally {
            if (prevOut == null) {
                System.clearProperty("rewind.jniObserveOut");
            } else {
                System.setProperty("rewind.jniObserveOut", prevOut);
            }
            RewindJniObserver.resetForSession();
            RewindJniObserver.setEnabledForTest(null);
        }

        Path classesDir = dir.resolve("disabled-jni-classes");
        Map<String, String> sources = new LinkedHashMap<>();
        sources.put("sample/DisabledJniNativeSample.java",
                "package sample;\n"
                + "public class DisabledJniNativeSample {\n"
                + "    public native void disabledProbeNative();\n"
                + "}\n");
        compileSources(classesDir, sources, false);

        RewindJniObserver.setEnabledForTest(Boolean.FALSE);
        try (TransformingDirClassLoader loader = new TransformingDirClassLoader(
                classesDir, Track1HardeningAndLifecycleTest.class.getClassLoader())) {
            loader.loadClass("sample.DisabledJniNativeSample");
            assertFalse(RewindJniObserver.isDeclaredNative(
                    "sample/DisabledJniNativeSample", "disabledProbeNative", "()V"),
                    "Declared native must not be registered when RewindJniObserver is disabled");
        } finally {
            RewindJniObserver.setEnabledForTest(null);
        }
    }

    @Test
    void rewindInternalThreadsAllowlistedInIsJvmInternalThread() throws Exception {
        Method isRewindInternalMethod =
                RewindScheduler.class.getDeclaredMethod("isRewindRuntimeInternalThread", String.class);
        isRewindInternalMethod.setAccessible(true);
        Method isJvmInternalMethod = RewindScheduler.class.getDeclaredMethod("isJvmInternalThread", String.class);
        isJvmInternalMethod.setAccessible(true);
        Method isJvmInternalObjMethod =
                RewindScheduler.class.getDeclaredMethod("isJvmInternalThreadObj", Thread.class);
        isJvmInternalObjMethod.setAccessible(true);

        assertTrue((Boolean) isRewindInternalMethod.invoke(null, "rewind-shutdown-flush"));
        assertTrue((Boolean) isRewindInternalMethod.invoke(null, "rewind-fault-telemetry-shutdown"));
        assertTrue((Boolean) isRewindInternalMethod.invoke(null, "rewind-exit-guard"));
        assertTrue((Boolean) isRewindInternalMethod.invoke(null, "rewind-watchdog"));
        assertTrue((Boolean) isRewindInternalMethod.invoke(null, "rewind-profile-sampler"));

        assertFalse((Boolean) isJvmInternalMethod.invoke(null, "rewind-watchdog"));
        assertFalse((Boolean) isJvmInternalObjMethod.invoke(null, new Thread(() -> {}, "rewind-watchdog")));
        Thread regWatchdog = new Thread(() -> {}, "rewind-watchdog");
        RewindScheduler.registerRuntimeInternalThread(regWatchdog);
        assertTrue((Boolean) isJvmInternalObjMethod.invoke(null, regWatchdog));

        assertFalse((Boolean) isRewindInternalMethod.invoke(null, "rewind-pool-1"));
        assertFalse((Boolean) isRewindInternalMethod.invoke(null, "rewind-tpe-1"));
        assertFalse((Boolean) isRewindInternalMethod.invoke(null, "rewind-http-bridge"));
        assertFalse((Boolean) isRewindInternalMethod.invoke(null, "rewind-httpclient-bridge"));
    }
}
