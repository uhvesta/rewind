package dev.rewind.rt;

import dev.rewind.agent.RewindAotTransformer;
import dev.rewind.agent.RewindClassTransformer;
import dev.rewind.agent.SbtFrameworkInvoker;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;
import org.junit.platform.engine.ExecutionRequest;
import org.junit.platform.engine.TestEngine;
import org.junit.runner.Description;
import org.junit.runner.notification.RunNotifier;
import org.junit.runners.ParentRunner;
import org.junit.runners.model.Statement;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.tree.AbstractInsnNode;
import org.objectweb.asm.tree.ClassNode;
import org.objectweb.asm.tree.MethodInsnNode;
import org.objectweb.asm.tree.MethodNode;

import javax.tools.JavaCompiler;
import javax.tools.JavaFileObject;
import javax.tools.StandardJavaFileManager;
import javax.tools.ToolProvider;
import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStreamWriter;
import java.lang.reflect.Constructor;
import java.lang.reflect.Field;
import java.lang.reflect.InvocationHandler;
import java.lang.reflect.Method;
import java.lang.reflect.Proxy;
import java.net.URL;
import java.net.URLClassLoader;
import java.net.UnknownHostException;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.security.MessageDigest;
import java.security.cert.CertificateExpiredException;
import java.security.cert.CertificateNotYetValidException;
import java.sql.ResultSet;
import java.sql.ResultSetMetaData;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.HashSet;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Set;
import java.util.TimeZone;
import java.util.concurrent.atomic.AtomicLong;
import java.util.concurrent.atomic.AtomicReference;
import java.util.jar.JarEntry;
import java.util.jar.JarFile;
import java.util.jar.JarOutputStream;

import static org.junit.jupiter.api.Assertions.*;
import static org.objectweb.asm.Opcodes.*;

@Timeout(30)
class Wave34RuntimeAndRunnersTest {

    private TimeZone savedTimeZone;
    private Locale savedLocale;
    private String savedNonDexProp;
    private String savedCollectionShuffleProp;

    @BeforeEach
    void setUp() {
        savedTimeZone = TimeZone.getDefault();
        savedLocale = Locale.getDefault();
        savedNonDexProp = System.getProperty("rewind.nonDexShuffle");
        savedCollectionShuffleProp = System.getProperty("rewind.collectionShuffle");
        RewindCapsuleV2Recorder.resetForTest();
        RewindNonDexShims.resetForTest();
        RewindVirtualThreadSupport.resetForTest();
    }

    @AfterEach
    void tearDown() {
        RewindCapsuleV2Recorder.resetForTest();
        RewindNonDexShims.resetForTest();
        RewindVirtualThreadSupport.resetForTest();
        restoreProperty("rewind.nonDexShuffle", savedNonDexProp);
        restoreProperty("rewind.collectionShuffle", savedCollectionShuffleProp);
        if (savedTimeZone != null) {
            TimeZone.setDefault(savedTimeZone);
        }
        if (savedLocale != null) {
            Locale.setDefault(savedLocale);
        }
    }

    private static void restoreProperty(String key, String value) {
        if (value == null) {
            System.clearProperty(key);
        } else {
            System.setProperty(key, value);
        }
    }

    // =========================================================================
    // 1. RewindCapsuleV2Recorder Tests
    // =========================================================================

    @Test
    void capsuleV2BinaryHeaderSlabsAndSha256(@TempDir Path tempDir) throws Exception {
        Path capsulePath = tempDir.resolve("capsule-v2.bin");
        RewindCapsuleV2Recorder.configure(
                capsulePath,
                0x1122334455667788L,
                Long.valueOf(42L),
                Integer.valueOf(7),
                9_000_000L,
                "UTC",
                "en-US");

        final long lockResourceId = 1001L;
        final long volResourceId = 2002L;
        final long rmwResourceId = 3003L;

        long t1Lock = RewindCapsuleV2Recorder.recordSync(
                RewindCapsuleV2Recorder.SyncOpKind.LOCK, lockResourceId, 10);
        long t1VolWrite = RewindCapsuleV2Recorder.recordSync(
                RewindCapsuleV2Recorder.SyncOpKind.VOLATILE_WRITE, volResourceId, 11);
        long t1Rmw = RewindCapsuleV2Recorder.recordSync(
                RewindCapsuleV2Recorder.SyncOpKind.ATOMIC_RMW, rmwResourceId, 12);
        final long t1Unlock = RewindCapsuleV2Recorder.recordSync(
                RewindCapsuleV2Recorder.SyncOpKind.UNLOCK, lockResourceId, 13);

        assertTrue(t1Lock < t1VolWrite);
        assertTrue(t1VolWrite < t1Rmw);
        assertTrue(t1Rmw < t1Unlock);

        final AtomicLong t2VolReadRef = new AtomicLong();
        final AtomicLong t2LockRef = new AtomicLong();
        final AtomicReference<Throwable> threadErr = new AtomicReference<Throwable>();
        Thread t2 = new Thread(new Runnable() {
            @Override
            public void run() {
                try {
                    long r = RewindCapsuleV2Recorder.recordSync(
                            RewindCapsuleV2Recorder.SyncOpKind.VOLATILE_READ, volResourceId, 20);
                    long l = RewindCapsuleV2Recorder.recordSync(
                            RewindCapsuleV2Recorder.SyncOpKind.LOCK, lockResourceId, 21);
                    t2VolReadRef.set(r);
                    t2LockRef.set(l);
                } catch (Throwable t) {
                    threadErr.set(t);
                }
            }
        }, "capsule-v2-worker");
        t2.start();
        t2.join();
        assertNull(threadErr.get());

        long t2VolRead = t2VolReadRef.get();
        long t2Lock = t2LockRef.get();
        assertEquals(t1VolWrite + 1L, t2VolRead);
        assertEquals(Math.max(t2VolRead, t1Unlock) + 1L, t2Lock);
        assertTrue(t2Lock > t1Unlock);

        RewindCapsuleV2Recorder.recordClockRng(
                RewindCapsuleV2Recorder.ClockRngKind.SYSTEM_CLOCK, 101, 123456L, -789L);
        RewindCapsuleV2Recorder.recordClockRng(
                RewindCapsuleV2Recorder.ClockRngKind.UNSEEDED_RNG, 102, 999L, 42L);

        // Verify 256 KB WIRE_SLAB_MAX_BYTES eviction cap (3 * 100 KB -> evicts first frame -> 200 KB).
        byte[] frame1 = new byte[100_000];
        frame1[0] = 1;
        byte[] frame2 = new byte[100_000];
        frame2[0] = 2;
        byte[] frame3 = new byte[100_000];
        frame3[0] = 3;

        RewindCapsuleV2Recorder.recordWireFrame(
                10L, RewindCapsuleV2Recorder.WireProtocol.HTTP,
                RewindCapsuleV2Recorder.WireDirection.OUTBOUND, frame1);
        RewindCapsuleV2Recorder.recordWireFrame(
                10L, RewindCapsuleV2Recorder.WireProtocol.HTTP,
                RewindCapsuleV2Recorder.WireDirection.INBOUND, frame2);
        RewindCapsuleV2Recorder.recordWireFrame(
                10L, RewindCapsuleV2Recorder.WireProtocol.HTTP,
                RewindCapsuleV2Recorder.WireDirection.INBOUND, frame3);

        assertTrue(RewindCapsuleV2Recorder.getWireSlabBytesUsed() <= RewindCapsuleV2Recorder.WIRE_SLAB_MAX_BYTES);
        assertEquals(200_000, RewindCapsuleV2Recorder.getWireSlabBytesUsed());
        List<RewindCapsuleV2Recorder.WireFrame> wireSnapshot = RewindCapsuleV2Recorder.snapshotWireFrames();
        assertEquals(2, wireSnapshot.size());
        assertEquals((byte) 2, wireSnapshot.get(0).payloadBytes[0]);
        assertEquals((byte) 3, wireSnapshot.get(1).payloadBytes[0]);

        RewindCapsuleV2Recorder.recordEnvVar("REWIND_ENV_KEY", "envVal");
        RewindCapsuleV2Recorder.recordSysProp("rewind.test.prop", "propVal");
        RewindCapsuleV2Recorder.recordWorkspaceFileRead("src/Demo.java");
        RewindCapsuleV2Recorder.recordWorkerPrefixTest("com.example.PrevTest#ok");

        Path written = RewindCapsuleV2Recorder.freezeOnFailure(
                "com.example.DemoTest#race", new AssertionError("boom"), true);
        assertEquals(capsulePath, written);
        assertTrue(Files.exists(capsulePath));

        byte[] bytes = Files.readAllBytes(capsulePath);
        assertTrue(bytes.length > 48);
        assertArrayEquals("RWCAP002".getBytes(StandardCharsets.US_ASCII), Arrays.copyOfRange(bytes, 0, 8));

        ByteBuffer buf = ByteBuffer.wrap(bytes).order(ByteOrder.LITTLE_ENDIAN);
        buf.position(8);
        assertEquals(2, buf.getInt());
        assertEquals(5, buf.getInt());

        for (int expectedTag = 1; expectedTag <= 5; expectedTag++) {
            int tag = buf.get() & 0xFF;
            assertEquals(expectedTag, tag);
            int slabLen = buf.getInt();
            assertTrue(slabLen >= 0);
            assertTrue(buf.position() + slabLen <= bytes.length - 32);
            buf.position(buf.position() + slabLen);
        }
        assertEquals(bytes.length - 32, buf.position());

        byte[] body = Arrays.copyOfRange(bytes, 0, bytes.length - 32);
        byte[] trailingDigest = Arrays.copyOfRange(bytes, bytes.length - 32, bytes.length);
        byte[] expectedDigest = MessageDigest.getInstance("SHA-256").digest(body);
        assertArrayEquals(expectedDigest, trailingDigest);

        assertTrue(RewindCapsuleV2Recorder.verifyBinarySha256(bytes));
        byte[] corrupted = bytes.clone();
        corrupted[16] ^= 0x01;
        assertFalse(RewindCapsuleV2Recorder.verifyBinarySha256(corrupted));
    }

    private static void recordOnShortLivedThread(long resourceId, long[] threadIdOut) throws InterruptedException {
        Thread t = new Thread(() -> {
            if (threadIdOut != null) {
                threadIdOut[0] = Thread.currentThread().getId();
            }
            RewindCapsuleV2Recorder.recordSync(RewindCapsuleV2Recorder.SyncOpKind.LOCK, resourceId, 1);
        });
        t.start();
        t.join();
    }

    /** A2:PROF-06: 2,000 short-lived threads over 200 resets must not grow the ring registry (64 KiB each). */
    @Test
    void capsuleV2RingRegistryStaysBoundedUnderThreadChurn() throws Exception {
        RewindCapsuleV2Recorder.configure(null);
        RewindCapsuleV2Recorder.resetOnPass();
        int baseline = RewindCapsuleV2Recorder.ringRegistrySize();
        int maxSeen = baseline;
        for (int gen = 0; gen < 200; gen++) {
            for (int i = 0; i < 10; i++) {
                recordOnShortLivedThread(1000L + i, null);
            }
            maxSeen = Math.max(maxSeen, RewindCapsuleV2Recorder.ringRegistrySize());
            RewindCapsuleV2Recorder.resetOnPass();
        }
        int after = RewindCapsuleV2Recorder.ringRegistrySize();
        assertTrue(after <= baseline,
                "rings of dead threads must be released at reset: baseline=" + baseline + " after=" + after);
        assertTrue(maxSeen <= baseline + 10,
                "registry may hold at most one generation of dead rings: baseline=" + baseline + " max=" + maxSeen);
    }

    /** A2:PROF-06: a dead thread's current-generation records stay dumpable until the next reset. */
    @Test
    void capsuleV2DeadThreadRingSurvivesUntilNextReset() throws Exception {
        RewindCapsuleV2Recorder.configure(null);
        int before = RewindCapsuleV2Recorder.ringRegistrySize();
        long[] deadTid = new long[1];
        recordOnShortLivedThread(4321L, deadTid);
        // A second registration runs the opportunistic prune; the dead ring holds current data and must stay.
        recordOnShortLivedThread(9999L, null);
        assertEquals(before + 2, RewindCapsuleV2Recorder.ringRegistrySize());
        boolean found = false;
        for (RewindCapsuleV2Recorder.SyncRingEntry e : RewindCapsuleV2Recorder.snapshotSyncEntries()) {
            if (e.threadId == deadTid[0] && e.resourceId == 4321L) {
                found = true;
            }
        }
        assertTrue(found, "dump before the reset must contain the dead thread's records");
        RewindCapsuleV2Recorder.resetOnPass();
        assertEquals(before, RewindCapsuleV2Recorder.ringRegistrySize());
        assertTrue(RewindCapsuleV2Recorder.snapshotSyncEntries().isEmpty());
    }

    /** A2:PROF-06: a live thread keeps its single ring across resets (no re-registration, no pruning). */
    @Test
    void capsuleV2LongLivedThreadKeepsOneRingAcrossResets() throws Exception {
        RewindCapsuleV2Recorder.configure(null);
        java.util.concurrent.SynchronousQueue<Integer> go = new java.util.concurrent.SynchronousQueue<>();
        java.util.concurrent.SynchronousQueue<Long> done = new java.util.concurrent.SynchronousQueue<>();
        Thread worker = new Thread(() -> {
            try {
                while (true) {
                    int round = go.take();
                    if (round < 0) {
                        return;
                    }
                    done.put(RewindCapsuleV2Recorder.recordSync(
                            RewindCapsuleV2Recorder.SyncOpKind.LOCK, 5000L + round, round));
                }
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
            }
        }, "capsule-long-lived");
        worker.start();
        go.put(0);
        assertTrue(done.take() > 0L);
        int size = RewindCapsuleV2Recorder.ringRegistrySize();
        for (int round = 1; round <= 50; round++) {
            RewindCapsuleV2Recorder.resetOnPass();
            go.put(round);
            assertTrue(done.take() > 0L);
            assertEquals(size, RewindCapsuleV2Recorder.ringRegistrySize());
            List<RewindCapsuleV2Recorder.SyncRingEntry> entries = RewindCapsuleV2Recorder.snapshotSyncEntries();
            assertEquals(1, entries.size());
            assertEquals(worker.getId(), entries.get(0).threadId);
            assertEquals(5000L + round, entries.get(0).resourceId);
        }
        go.put(-1);
        worker.join();
        RewindCapsuleV2Recorder.resetOnPass();
        assertEquals(size - 1, RewindCapsuleV2Recorder.ringRegistrySize());
    }

    @Test
    void capsuleV2PassResetZeroDiskWritesAndFreezeBeforeTeardown(@TempDir Path tempDir) {
        Path passPath = tempDir.resolve("never-created/capsule-v2.bin");
        RewindCapsuleV2Recorder.configure(passPath);

        RewindCapsuleV2Recorder.recordSync(RewindCapsuleV2Recorder.SyncOpKind.LOCK, 55L, 1);
        RewindCapsuleV2Recorder.recordWireFrame(
                1L,
                RewindCapsuleV2Recorder.WireProtocol.TCP,
                RewindCapsuleV2Recorder.WireDirection.INBOUND,
                "ping".getBytes(StandardCharsets.UTF_8));
        assertEquals(1, RewindCapsuleV2Recorder.snapshotSyncEntries().size());
        assertEquals(1, RewindCapsuleV2Recorder.snapshotWireFrames().size());

        RewindCapsuleV2Recorder.resetOnPass();
        assertFalse(Files.exists(passPath));
        assertFalse(Files.exists(passPath.getParent()));
        assertTrue(RewindCapsuleV2Recorder.snapshotSyncEntries().isEmpty());
        assertTrue(RewindCapsuleV2Recorder.snapshotWireFrames().isEmpty());

        RewindCapsuleV2Recorder.recordSync(RewindCapsuleV2Recorder.SyncOpKind.LOCK, 77L, 2);
        assertEquals(1, RewindCapsuleV2Recorder.snapshotSyncEntries().size());

        RewindCapsuleV2Recorder.freezeOnFailure("Target#m", new AssertionError("assert failed"), true);
        assertTrue(Files.exists(passPath));

        // Simulate @AfterEach teardown attempting extra writes and a second freeze.
        long afterFreezeSync = RewindCapsuleV2Recorder.recordSync(
                RewindCapsuleV2Recorder.SyncOpKind.UNLOCK, 77L, 3);
        assertEquals(0L, afterFreezeSync);
        RewindCapsuleV2Recorder.recordWireFrame(
                2L,
                RewindCapsuleV2Recorder.WireProtocol.HTTP,
                RewindCapsuleV2Recorder.WireDirection.INBOUND,
                "teardown".getBytes(StandardCharsets.UTF_8));
        Path secondFreeze = RewindCapsuleV2Recorder.freezeOnFailure(
                "AfterEach", new RuntimeException("teardown"), false);
        assertNull(secondFreeze);

        assertTrue(RewindCapsuleV2Recorder.isFrozen());
        assertEquals(1, RewindCapsuleV2Recorder.snapshotSyncEntries().size());
        assertTrue(RewindCapsuleV2Recorder.snapshotWireFrames().isEmpty());
        assertTrue(RewindCapsuleV2Recorder.getFailureAnchor().frozenBeforeTeardown);
        assertEquals("assert failed", RewindCapsuleV2Recorder.getFailureAnchor().message);
        assertEquals("Target#m", RewindCapsuleV2Recorder.getFailureAnchor().targetId);
    }

    private static long recordSyncOnNewThread(RewindCapsuleV2Recorder.SyncOpKind[] kinds, long[] resources)
            throws InterruptedException {
        final long[] last = new long[1];
        Thread t = new Thread(() -> {
            for (int i = 0; i < kinds.length; i++) {
                last[0] = RewindCapsuleV2Recorder.recordSync(kinds[i], resources[i], i);
            }
        });
        t.start();
        t.join();
        return last[0];
    }

    /** A2:PROF-07: unpark(t) releases to t's park (not the reverse); resetOnPass drops old epochs. */
    @Test
    void capsuleV2UnparkHappensBeforeParkAndResetOnPassClearsEpochs() throws Exception {
        RewindCapsuleV2Recorder.configure(null);
        RewindCapsuleV2Recorder.SyncOpKind lock = RewindCapsuleV2Recorder.SyncOpKind.LOCK;
        long parked = 4242L;
        // Unparker: ten unrelated acquires raise its epoch to 10, then unpark(parked) at epoch 11.
        long unparkClock = recordSyncOnNewThread(
                new RewindCapsuleV2Recorder.SyncOpKind[]{lock, lock, lock, lock, lock, lock, lock, lock, lock, lock,
                        RewindCapsuleV2Recorder.SyncOpKind.UNPARK},
                new long[]{9001L, 9002L, 9003L, 9004L, 9005L, 9006L, 9007L, 9008L, 9009L, 9010L, parked});
        assertEquals(11L, unparkClock);
        long parkClock = recordSyncOnNewThread(
                new RewindCapsuleV2Recorder.SyncOpKind[]{RewindCapsuleV2Recorder.SyncOpKind.PARK},
                new long[]{parked});
        assertTrue(parkClock > unparkClock,
                "park must acquire the unparker's epoch: park=" + parkClock + " unpark=" + unparkClock);

        long released = 777L;
        long unlockClock = recordSyncOnNewThread(
                new RewindCapsuleV2Recorder.SyncOpKind[]{lock, lock, lock, RewindCapsuleV2Recorder.SyncOpKind.UNLOCK},
                new long[]{9101L, 9102L, 9103L, released});
        assertEquals(4L, unlockClock);
        RewindCapsuleV2Recorder.resetOnPass();
        long nextTestLock = recordSyncOnNewThread(
                new RewindCapsuleV2Recorder.SyncOpKind[]{lock}, new long[]{released});
        assertEquals(1L, nextTestLock, "a passing test's epochs must not order the next test's events");
    }

    /** A2:PROF-08: empty frames are bounded by a frame budget; truncation and eviction are counted. */
    @Test
    void capsuleV2WireSlabBoundsFrameCountAndCountsLoss() {
        RewindCapsuleV2Recorder.configure(null);
        int max = RewindCapsuleV2Recorder.WIRE_SLAB_MAX_FRAMES;
        for (int i = 0; i < max + 1000; i++) {
            RewindCapsuleV2Recorder.recordWireFrame(
                    i,
                    RewindCapsuleV2Recorder.WireProtocol.TCP,
                    RewindCapsuleV2Recorder.WireDirection.INBOUND,
                    new byte[0]);
        }
        List<RewindCapsuleV2Recorder.WireFrame> frames = RewindCapsuleV2Recorder.snapshotWireFrames();
        assertEquals(max, frames.size(), "empty frames must not grow the slab past its frame budget");
        assertEquals(1000L, frames.get(0).connId, "oldest frames are evicted first");
        assertEquals(1000L, RewindCapsuleV2Recorder.getWireFramesEvicted());
        assertEquals(0L, RewindCapsuleV2Recorder.getWireFramesTruncated());

        RewindCapsuleV2Recorder.recordWireFrame(
                1L,
                RewindCapsuleV2Recorder.WireProtocol.HTTP,
                RewindCapsuleV2Recorder.WireDirection.OUTBOUND,
                new byte[RewindCapsuleV2Recorder.WIRE_SLAB_MAX_BYTES + 10]);
        assertEquals(1L, RewindCapsuleV2Recorder.getWireFramesTruncated());
        assertTrue(RewindCapsuleV2Recorder.getWireSlabBytesUsed() <= RewindCapsuleV2Recorder.WIRE_SLAB_MAX_BYTES);
        assertTrue(RewindCapsuleV2Recorder.snapshotWireFrames().size() <= max);

        RewindCapsuleV2Recorder.resetOnPass();
        assertEquals(0L, RewindCapsuleV2Recorder.getWireFramesEvicted());
        assertEquals(0L, RewindCapsuleV2Recorder.getWireFramesTruncated());
    }

    // =========================================================================
    // 2. RewindNonDexShims + Boundary Chaos Tests
    // =========================================================================

    @Test
    void sqlRowShuffleUnorderedVsOrderedZeroFp() throws Exception {
        String unordered = "SELECT id, name FROM users WHERE active = 1";
        String ordered = "SELECT id, name FROM users ORDER BY id";

        assertTrue(RewindNonDexShims.isUnorderedSelect(unordered));
        assertFalse(RewindNonDexShims.isUnorderedSelect(ordered));
        assertTrue(RewindNonDexShims.isUnorderedSelect(
                "SELECT id, ROW_NUMBER() OVER (ORDER BY id) FROM users"));
        assertTrue(RewindNonDexShims.isUnorderedSelect(
                "SELECT * FROM (SELECT id FROM users ORDER BY id) sub"));
        assertTrue(RewindNonDexShims.isUnorderedSelect(
                "SELECT id FROM users -- ORDER BY id"));
        assertFalse(RewindNonDexShims.isUnorderedSelect("UPDATE users SET name = 'x'"));

        List<Integer> rows = Arrays.asList(1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12);
        List<Integer> s1a = RewindNonDexShims.shuffleSqlRows(unordered, rows, 101L);
        List<Integer> s1b = RewindNonDexShims.shuffleSqlRows(unordered, rows, 101L);
        List<Integer> s2 = RewindNonDexShims.shuffleSqlRows(unordered, rows, 202L);

        assertEquals(s1a, s1b);
        assertNotEquals(s1a, s2);
        assertEquals(new HashSet<Integer>(rows), new HashSet<Integer>(s1a));
        assertEquals(rows, RewindNonDexShims.shuffleSqlRows(ordered, rows, 101L));

        List<Object[]> jdbcRows = new ArrayList<Object[]>();
        for (int i = 1; i <= 12; i++) {
            jdbcRows.add(new Object[]{Integer.valueOf(i), "user-" + i});
        }

        ResultSet orderedRs = createProxyResultSet(jdbcRows);
        Object orderedWrapped = RewindNonDexShims.wrapJdbcResultSet(ordered, orderedRs, 101L);
        assertSame(orderedRs, orderedWrapped);

        ResultSet wrappedA = (ResultSet) RewindNonDexShims.wrapJdbcResultSet(
                unordered, createProxyResultSet(jdbcRows), 101L);
        ResultSet wrappedB = (ResultSet) RewindNonDexShims.wrapJdbcResultSet(
                unordered, createProxyResultSet(jdbcRows), 101L);
        ResultSet wrappedC = (ResultSet) RewindNonDexShims.wrapJdbcResultSet(
                unordered, createProxyResultSet(jdbcRows), 202L);

        List<Integer> idsA = readIds(wrappedA);
        List<Integer> idsB = readIds(wrappedB);
        List<Integer> idsC = readIds(wrappedC);

        assertEquals(12, idsA.size());
        assertEquals(idsA, idsB);
        assertNotEquals(idsA, idsC);
        assertEquals(new HashSet<Integer>(rows), new HashSet<Integer>(idsA));
    }

    private static List<Integer> readIds(ResultSet rs) throws Exception {
        List<Integer> ids = new ArrayList<Integer>();
        while (rs.next()) {
            int id = rs.getInt(1);
            assertEquals("user-" + id, rs.getString(2));
            assertEquals(Integer.valueOf(id), rs.getObject(1));
            ids.add(Integer.valueOf(id));
        }
        return ids;
    }

    private static ResultSet createProxyResultSet(final List<Object[]> rows) {
        final ClassLoader cl = Wave34RuntimeAndRunnersTest.class.getClassLoader();
        final ResultSetMetaData meta = (ResultSetMetaData) Proxy.newProxyInstance(
                cl,
                new Class<?>[]{ResultSetMetaData.class},
                new InvocationHandler() {
                    @Override
                    public Object invoke(Object proxy, Method method, Object[] args) {
                        String name = method.getName();
                        if ("getColumnCount".equals(name)) {
                            return Integer.valueOf(2);
                        }
                        if ("getColumnLabel".equals(name) || "getColumnName".equals(name)) {
                            int col = ((Integer) args[0]).intValue();
                            return col == 1 ? "id" : "name";
                        }
                        return null;
                    }
                });

        return (ResultSet) Proxy.newProxyInstance(
                cl,
                new Class<?>[]{ResultSet.class},
                new InvocationHandler() {
                    private int cursor = -1;

                    @Override
                    public Object invoke(Object proxy, Method method, Object[] args) {
                        String name = method.getName();
                        if ("getMetaData".equals(name)) {
                            return meta;
                        }
                        if ("next".equals(name)) {
                            cursor++;
                            return Boolean.valueOf(cursor < rows.size());
                        }
                        if ("getObject".equals(name) && args != null && args.length == 1) {
                            int col = ((Integer) args[0]).intValue();
                            return rows.get(cursor)[col - 1];
                        }
                        if ("getString".equals(name) && args != null && args.length == 1) {
                            int col = ((Integer) args[0]).intValue();
                            Object v = rows.get(cursor)[col - 1];
                            return v == null ? null : String.valueOf(v);
                        }
                        if ("getInt".equals(name) && args != null && args.length == 1) {
                            int col = ((Integer) args[0]).intValue();
                            return Integer.valueOf(((Number) rows.get(cursor)[col - 1]).intValue());
                        }
                        return null;
                    }
                });
    }

    @Test
    void fsCaseMismatchDetection(@TempDir Path tempDir) throws IOException {
        Path exact = tempDir.resolve("config.json");
        Files.write(exact, "{}".getBytes(StandardCharsets.UTF_8));

        assertNull(RewindNonDexShims.checkFsCaseMismatch(exact.toFile()));
        assertTrue(RewindNonDexShims.getFsCaseMismatchFindings().isEmpty());

        Path mismatched = tempDir.resolve("Config.json");
        RewindNonDexShims.FsCaseMismatchFinding finding =
                RewindNonDexShims.checkFsCaseMismatch(mismatched.toFile());

        if (Files.exists(mismatched)) {
            assertNotNull(finding);
            assertEquals("Config.json", finding.requestedName);
            assertEquals("config.json", finding.canonicalName);
            assertEquals(1, RewindNonDexShims.getFsCaseMismatchFindings().size());
            assertEquals(finding, RewindNonDexShims.getFsCaseMismatchFindings().get(0));
        } else {
            assertNull(finding);
            assertTrue(RewindNonDexShims.getFsCaseMismatchFindings().isEmpty());
        }
    }

    @SuppressWarnings("unused")
    public static final class SampleMembers {
        public int f0;
        public int f1;
        public int f2;
        public int f3;
        public int f4;
        public int f5;
        public int f6;
        public int f7;

        public SampleMembers() {}
        public SampleMembers(int a) {}
        public SampleMembers(long a) {}
        public SampleMembers(String a) {}
        public SampleMembers(boolean a) {}
        public SampleMembers(int a, String b) {}

        public void m0() {}
        public void m1() {}
        public void m2() {}
        public void m3() {}
        public void m4() {}
        public void m5() {}
        public void m6() {}
        public void m7() {}
    }

    private interface DummyProvider {}
    private static final class ProviderA implements DummyProvider {}
    private static final class ProviderB implements DummyProvider {}
    private static final class ProviderC implements DummyProvider {}
    private static final class ProviderD implements DummyProvider {}
    private static final class ProviderE implements DummyProvider {}
    private static final class ProviderF implements DummyProvider {}

    @Test
    void classMembersDirEntriesAndServiceProvidersShuffle() {
        Field[] fields = SampleMembers.class.getDeclaredFields();
        Field[] reversedFields = reverseArray(fields.clone());
        assertArrayEquals(
                RewindNonDexShims.shuffleClassMembers(fields, 11L),
                RewindNonDexShims.shuffleClassMembers(reversedFields, 11L));
        assertFalse(Arrays.equals(
                RewindNonDexShims.shuffleClassMembers(fields, 11L),
                RewindNonDexShims.shuffleClassMembers(fields, 22L)));

        System.clearProperty("rewind.nonDexShuffle");
        System.clearProperty("rewind.collectionShuffle");
        assertSame(fields, RewindNonDexShims.maybeShuffleClassMembers(fields, 11L));

        Method[] methods = SampleMembers.class.getDeclaredMethods();
        Method[] reversedMethods = reverseArray(methods.clone());
        assertArrayEquals(
                RewindNonDexShims.shuffleClassMembers(methods, 33L),
                RewindNonDexShims.shuffleClassMembers(reversedMethods, 33L));
        assertFalse(Arrays.equals(
                RewindNonDexShims.shuffleClassMembers(methods, 33L),
                RewindNonDexShims.shuffleClassMembers(methods, 44L)));

        Constructor<?>[] ctors = SampleMembers.class.getDeclaredConstructors();
        Constructor<?>[] reversedCtors = reverseArray(ctors.clone());
        assertArrayEquals(
                RewindNonDexShims.shuffleClassMembers(ctors, 55L),
                RewindNonDexShims.shuffleClassMembers(reversedCtors, 55L));
        assertFalse(Arrays.equals(
                RewindNonDexShims.shuffleClassMembers(ctors, 55L),
                RewindNonDexShims.shuffleClassMembers(ctors, 66L)));

        List<Path> dirEntries = Arrays.asList(
                Paths.get("a"), Paths.get("b"), Paths.get("c"), Paths.get("d"),
                Paths.get("e"), Paths.get("f"), Paths.get("g"), Paths.get("h"));
        List<Path> revDirEntries = new ArrayList<Path>(dirEntries);
        Collections.reverse(revDirEntries);
        assertEquals(
                RewindNonDexShims.shuffleDirectoryEntries(dirEntries, 77L),
                RewindNonDexShims.shuffleDirectoryEntries(revDirEntries, 77L));
        assertNotEquals(
                RewindNonDexShims.shuffleDirectoryEntries(dirEntries, 77L),
                RewindNonDexShims.shuffleDirectoryEntries(dirEntries, 88L));

        List<DummyProvider> providers = Arrays.<DummyProvider>asList(
                new ProviderA(), new ProviderB(), new ProviderC(),
                new ProviderD(), new ProviderE(), new ProviderF());
        List<DummyProvider> revProviders = new ArrayList<DummyProvider>(providers);
        Collections.reverse(revProviders);
        assertEquals(
                RewindNonDexShims.shuffleServiceProviders(providers, 99L),
                RewindNonDexShims.shuffleServiceProviders(revProviders, 99L));
        assertNotEquals(
                RewindNonDexShims.shuffleServiceProviders(providers, 99L),
                RewindNonDexShims.shuffleServiceProviders(providers, 100L));
    }

    private static <T> T[] reverseArray(T[] arr) {
        for (int i = 0, j = arr.length - 1; i < j; i++, j--) {
            T tmp = arr[i];
            arr[i] = arr[j];
            arr[j] = tmp;
        }
        return arr;
    }

    @Test
    void boundaryChaosHelpersAndNetReplay() throws Exception {
        // --tz-chaos
        TimeZone chosenTz = RewindNonDexShims.selectChaosTimeZone(42L);
        assertTrue(Arrays.asList(RewindNonDexShims.TZ_CHAOS_PRESETS).contains(chosenTz.getID()));
        TimeZone prevTz = RewindNonDexShims.applyTimeZoneChaos(42L);
        try {
            assertEquals(chosenTz.getID(), TimeZone.getDefault().getID());
        } finally {
            RewindNonDexShims.restoreTimeZone(prevTz);
        }
        assertEquals(prevTz.getID(), TimeZone.getDefault().getID());

        // --locale-chaos (including Turkish "i" dotless/dotted uppercase behavior)
        Set<String> seenLocales = new HashSet<String>();
        long trSeed = -1L;
        for (long s = 0; s < 32; s++) {
            Locale loc = RewindNonDexShims.selectChaosLocale(s);
            String tag = loc.toLanguageTag();
            assertTrue(Arrays.asList(RewindNonDexShims.LOCALE_CHAOS_PRESETS).contains(tag));
            seenLocales.add(tag);
            if ("tr-TR".equals(tag) && trSeed < 0L) {
                trSeed = s;
            }
        }
        assertEquals(2, seenLocales.size());
        assertTrue(trSeed >= 0L);

        Locale prevLocale = RewindNonDexShims.applyLocaleChaos(trSeed);
        try {
            assertEquals("tr-TR", Locale.getDefault().toLanguageTag());
            assertEquals("\u0130", "i".toUpperCase(Locale.getDefault()));
        } finally {
            RewindNonDexShims.restoreLocale(prevLocale);
        }
        assertEquals(prevLocale, Locale.getDefault());

        // --fs-chaos
        byte[] expectedBytes = new byte[1024];
        for (int i = 0; i < expectedBytes.length; i++) {
            expectedBytes[i] = (byte) (i * 31 + 7);
        }
        InputStream shortIn = RewindNonDexShims.wrapInputStreamForShortReads(
                new ByteArrayInputStream(expectedBytes), 77L);
        ByteArrayOutputStream collected = new ByteArrayOutputStream();
        byte[] buf = new byte[256];
        boolean observedPartialRead = false;
        int n;
        while ((n = shortIn.read(buf, 0, buf.length)) != -1) {
            if (n < buf.length && collected.size() + n < expectedBytes.length) {
                observedPartialRead = true;
            }
            collected.write(buf, 0, n);
        }
        assertTrue(observedPartialRead);
        assertArrayEquals(expectedBytes, collected.toByteArray());

        // --dns-chaos
        List<String> dnsAddrs = Arrays.asList("10.0.0.4", "10.0.0.1", "10.0.0.3", "10.0.0.2", "10.0.0.5");
        List<String> dns1 = RewindNonDexShims.resolveWithDnsChaos("svc.internal", dnsAddrs, 12L, "shuffle");
        List<String> dns2 = RewindNonDexShims.resolveWithDnsChaos("svc.internal", dnsAddrs, 12L, "shuffle");
        assertEquals(dns1, dns2);
        assertEquals(new HashSet<String>(dnsAddrs), new HashSet<String>(dns1));
        assertThrows(UnknownHostException.class,
                () -> RewindNonDexShims.resolveWithDnsChaos("svc.internal", dnsAddrs, 12L, "nxdomain"));

        // --cert-expiry-chaos
        long nowMs = 1_700_000_000_000L;
        long dayMs = 86_400_000L;
        long notBefore = nowMs - 10L * dayMs;
        long notAfter = nowMs + 10L * dayMs;
        assertDoesNotThrow(() -> RewindNonDexShims.checkCertExpiryChaos(notBefore, notAfter, nowMs, 0L));
        assertThrows(CertificateExpiredException.class,
                () -> RewindNonDexShims.checkCertExpiryChaos(notBefore, notAfter, nowMs, 11L));
        assertThrows(CertificateNotYetValidException.class,
                () -> RewindNonDexShims.checkCertExpiryChaos(notBefore, notAfter, nowMs, -11L));

        // --net-record / --net-replay wired to RewindCapsuleV2Recorder
        RewindCapsuleV2Recorder.configure(null);
        byte[] outReq = "GET /health HTTP/1.1\r\n\r\n".getBytes(StandardCharsets.UTF_8);
        byte[] inResp1 = "HTTP/1.1 200 OK\r\n\r\nfirst".getBytes(StandardCharsets.UTF_8);
        byte[] inResp2 = "HTTP/1.1 200 OK\r\n\r\nsecond".getBytes(StandardCharsets.UTF_8);

        RewindNonDexShims.recordNetFrame(
                7L, RewindCapsuleV2Recorder.WireProtocol.HTTP,
                RewindCapsuleV2Recorder.WireDirection.OUTBOUND, outReq);
        RewindNonDexShims.recordNetFrame(
                7L, RewindCapsuleV2Recorder.WireProtocol.HTTP,
                RewindCapsuleV2Recorder.WireDirection.INBOUND, inResp1);
        RewindNonDexShims.recordNetFrame(
                7L, RewindCapsuleV2Recorder.WireProtocol.HTTP,
                RewindCapsuleV2Recorder.WireDirection.INBOUND, inResp2);

        RewindNonDexShims.loadNetReplayFromRecorder();
        assertArrayEquals(inResp1, RewindNonDexShims.nextNetReplayInbound(
                7L, RewindCapsuleV2Recorder.WireProtocol.HTTP));
        assertArrayEquals(inResp2, RewindNonDexShims.nextNetReplayInbound(
                7L, RewindCapsuleV2Recorder.WireProtocol.HTTP));
        assertNull(RewindNonDexShims.nextNetReplayInbound(
                7L, RewindCapsuleV2Recorder.WireProtocol.HTTP));
    }

    // =========================================================================
    // 3. RewindVirtualThreadSupport Tests
    // =========================================================================

    @Test
    void virtualThreadCarrierPinningAndDeterministicScheduler() {
        RewindVirtualThreadSupport.setSimulatedVirtualThreadForTest(true);
        try {
            assertTrue(RewindVirtualThreadSupport.isVirtualThread(Thread.currentThread()));
            assertTrue(RewindVirtualThreadSupport.recordCarrierPinning(new Object(), "PinTest.java:42"));
            assertTrue(RewindVirtualThreadSupport.recordJniCarrierPinning("nativeOp", "PinTest.java:50"));
        } finally {
            RewindVirtualThreadSupport.setSimulatedVirtualThreadForTest(false);
        }

        List<RewindVirtualThreadSupport.CarrierPinningFinding> findings =
                RewindVirtualThreadSupport.getCarrierPinningFindings();
        assertEquals(2, findings.size());
        assertEquals("synchronized_monitor", findings.get(0).reason);
        assertEquals("PinTest.java:42", findings.get(0).location);
        assertEquals("jni_monitor", findings.get(1).reason);
        assertEquals("nativeOp", findings.get(1).monitorClass);
        assertEquals("PinTest.java:50", findings.get(1).location);

        RewindVirtualThreadSupport.DeterministicVirtualThreadScheduler s1 =
                new RewindVirtualThreadSupport.DeterministicVirtualThreadScheduler(1337L);
        RewindVirtualThreadSupport.DeterministicVirtualThreadScheduler s2 =
                new RewindVirtualThreadSupport.DeterministicVirtualThreadScheduler(1337L);
        RewindVirtualThreadSupport.DeterministicVirtualThreadScheduler s3 =
                new RewindVirtualThreadSupport.DeterministicVirtualThreadScheduler(9999L);

        Runnable noop = new Runnable() {
            @Override
            public void run() {
            }
        };
        for (int i = 0; i < 8; i++) {
            s1.execute(noop);
            s2.execute(noop);
            s3.execute(noop);
        }

        assertEquals(8, s1.drainAll());
        assertEquals(8, s2.drainAll());
        assertEquals(8, s3.drainAll());
        assertEquals(s1.getExecutedTaskIds(), s2.getExecutedTaskIds());
        assertNotEquals(s1.getExecutedTaskIds(), s3.getExecutedTaskIds());
    }

    @Test
    void kotlinGlobalScopeLeakAndUnsafeParkHooks() {
        final class GlobalScope {}

        assertTrue(RewindVirtualThreadSupport.onCoroutineLaunch(
                new GlobalScope(), "launch", "CoroTest.kt:19"));
        assertTrue(RewindVirtualThreadSupport.onCoroutineLaunch(
                "kotlinx.coroutines.GlobalScope", "async", "CoroTest.kt:25"));
        assertFalse(RewindVirtualThreadSupport.onCoroutineLaunch(
                new Object(), "launch", "CoroTest.kt:30"));

        List<RewindVirtualThreadSupport.GlobalScopeLeakFinding> leaks =
                RewindVirtualThreadSupport.getGlobalScopeLeakFindings();
        assertEquals(2, leaks.size());
        assertEquals("CoroTest.kt:19", leaks.get(0).location);
        assertEquals("kotlinx.coroutines.GlobalScope", leaks.get(1).scopeClass);

        long parkBefore = RewindVirtualThreadSupport.getUnsafeParkCount();
        long unparkBefore = RewindVirtualThreadSupport.getUnsafeUnparkCount();
        RewindVirtualThreadSupport.onUnsafePark(false, 100L, "CustomAqs.java:10");
        RewindVirtualThreadSupport.onUnsafeUnpark(Thread.currentThread(), "CustomAqs.java:20");
        assertEquals(parkBefore + 1L, RewindVirtualThreadSupport.getUnsafeParkCount());
        assertEquals(unparkBefore + 1L, RewindVirtualThreadSupport.getUnsafeUnparkCount());
    }

    @Test
    void springTransactionalUncommittedAsyncRead() {
        RewindVirtualThreadSupport.onTransactionalBoundaryEnter(
                "OrderService.create", "OrderService.java:30");
        assertTrue(RewindVirtualThreadSupport.isInsideUncommittedTransaction());

        RewindVirtualThreadSupport.TxToken token =
                RewindVirtualThreadSupport.captureTxTokenForAsyncHandoff(
                        "orders_table", "OrderService.java:35");
        assertNotNull(token);
        assertFalse(token.isCommitted());

        assertTrue(RewindVirtualThreadSupport.onAsyncWorkerRead(token, "AsyncWorker.java:12"));
        List<RewindVirtualThreadSupport.UncommittedAsyncReadFinding> findings =
                RewindVirtualThreadSupport.getUncommittedAsyncReadFindings();
        assertEquals(1, findings.size());
        assertEquals("orders_table", findings.get(0).resource);
        assertEquals("AsyncWorker.java:12", findings.get(0).readLocation);

        RewindVirtualThreadSupport.onTransactionalBoundaryExit(
                "OrderService.create", true, "OrderService.java:40");
        assertTrue(token.isCommitted());
        assertFalse(RewindVirtualThreadSupport.isInsideUncommittedTransaction());

        assertFalse(RewindVirtualThreadSupport.onAsyncWorkerRead(token, "AsyncWorker.java:18"));
        assertEquals(1, RewindVirtualThreadSupport.getUncommittedAsyncReadFindings().size());
    }

    // =========================================================================
    // 4. SbtFrameworkInvoker Test (with runtime-compiled sbt.testing.*)
    // =========================================================================

    @Test
    void sbtFrameworkInvokerExecutesPassingAndFailingSuites(@TempDir Path tempDir) throws Throwable {
        Path srcDir = tempDir.resolve("sbt-src");
        Path classesDir = tempDir.resolve("sbt-classes");
        Files.createDirectories(srcDir);
        Files.createDirectories(classesDir);

        Map<String, String> sources = new LinkedHashMap<String, String>();
        sources.put("sbt/testing/Fingerprint.java",
                "package sbt.testing;\npublic interface Fingerprint {}\n");
        sources.put("sbt/testing/SubclassFingerprint.java",
                "package sbt.testing;\n"
                        + "public interface SubclassFingerprint extends Fingerprint {\n"
                        + "  boolean isModule();\n"
                        + "  String superclassName();\n"
                        + "  boolean requireNoArgConstructor();\n"
                        + "}\n");
        sources.put("sbt/testing/AnnotatedFingerprint.java",
                "package sbt.testing;\n"
                        + "public interface AnnotatedFingerprint extends Fingerprint {\n"
                        + "  boolean isModule();\n"
                        + "  String annotationName();\n"
                        + "}\n");
        sources.put("sbt/testing/Selector.java",
                "package sbt.testing;\npublic class Selector {}\n");
        sources.put("sbt/testing/SuiteSelector.java",
                "package sbt.testing;\npublic class SuiteSelector extends Selector { public SuiteSelector() {} }\n");
        sources.put("sbt/testing/TestSelector.java",
                "package sbt.testing;\n"
                        + "public class TestSelector extends Selector {\n"
                        + "  private final String testName;\n"
                        + "  public TestSelector(String testName) { this.testName = testName; }\n"
                        + "  public String testName() { return testName; }\n"
                        + "}\n");
        sources.put("sbt/testing/TaskDef.java",
                "package sbt.testing;\n"
                        + "public final class TaskDef {\n"
                        + "  private final String fqn;\n"
                        + "  private final Fingerprint fp;\n"
                        + "  private final boolean explicit;\n"
                        + "  private final Selector[] selectors;\n"
                        + "  public TaskDef(String fqn, Fingerprint fp, boolean explicit, Selector[] selectors) {\n"
                        + "    this.fqn = fqn; this.fp = fp; this.explicit = explicit; this.selectors = selectors;\n"
                        + "  }\n"
                        + "  public String fullyQualifiedName() { return fqn; }\n"
                        + "  public Fingerprint fingerprint() { return fp; }\n"
                        + "  public Selector[] selectors() { return selectors; }\n"
                        + "}\n");
        sources.put("sbt/testing/Status.java",
                "package sbt.testing;\n"
                        + "public enum Status { Success, Error, Failure, Skipped, Ignored, Canceled, Pending }\n");
        sources.put("sbt/testing/OptionalThrowable.java",
                "package sbt.testing;\n"
                        + "public final class OptionalThrowable {\n"
                        + "  private final Throwable t;\n"
                        + "  public OptionalThrowable() { this.t = null; }\n"
                        + "  public OptionalThrowable(Throwable t) { this.t = t; }\n"
                        + "  public boolean isDefined() { return t != null; }\n"
                        + "  public Throwable get() { return t; }\n"
                        + "}\n");
        sources.put("sbt/testing/Event.java",
                "package sbt.testing;\n"
                        + "public interface Event {\n"
                        + "  Status status();\n"
                        + "  OptionalThrowable throwable();\n"
                        + "}\n");
        sources.put("sbt/testing/EventHandler.java",
                "package sbt.testing;\npublic interface EventHandler { void handle(Event event); }\n");
        sources.put("sbt/testing/Logger.java",
                "package sbt.testing;\n"
                        + "public interface Logger {\n"
                        + "  boolean ansiCodesSupported();\n"
                        + "  void error(String msg);\n"
                        + "  void warn(String msg);\n"
                        + "  void info(String msg);\n"
                        + "  void debug(String msg);\n"
                        + "  void trace(Throwable t);\n"
                        + "}\n");
        sources.put("sbt/testing/Task.java",
                "package sbt.testing;\n"
                        + "public interface Task { Task[] execute(EventHandler handler, Logger[] loggers); }\n");
        sources.put("sbt/testing/Runner.java",
                "package sbt.testing;\n"
                        + "public interface Runner { Task[] tasks(TaskDef[] taskDefs); String done(); }\n");
        sources.put("sbt/testing/Framework.java",
                "package sbt.testing;\n"
                        + "public interface Framework {\n"
                        + "  String name();\n"
                        + "  Fingerprint[] fingerprints();\n"
                        + "  Runner runner(String[] args, String[] remoteArgs, ClassLoader testClassLoader);\n"
                        + "}\n");
        sources.put("mocksbt/MockBaseSuite.java",
                "package mocksbt;\npublic abstract class MockBaseSuite { public abstract void runSuite() throws Throwable; }\n");
        sources.put("mocksbt/MockPassingSuite.java",
                "package mocksbt;\n"
                        + "public class MockPassingSuite extends MockBaseSuite {\n"
                        + "  public static int runs = 0;\n"
                        + "  @Override public void runSuite() { runs++; }\n"
                        + "}\n");
        sources.put("mocksbt/MockFailingSuite.java",
                "package mocksbt;\n"
                        + "public class MockFailingSuite extends MockBaseSuite {\n"
                        + "  @Override public void runSuite() { throw new AssertionError(\"sbt failure boom\"); }\n"
                        + "}\n");
        sources.put("mocksbt/MockSbtFramework.java",
                "package mocksbt;\n"
                        + "import sbt.testing.*;\n"
                        + "public class MockSbtFramework implements Framework {\n"
                        + "  @Override public String name() { return \"mock-sbt\"; }\n"
                        + "  @Override public Fingerprint[] fingerprints() {\n"
                        + "    return new Fingerprint[] { new SubclassFingerprint() {\n"
                        + "      @Override public boolean isModule() { return false; }\n"
                        + "      @Override public String superclassName() { return \"mocksbt.MockBaseSuite\"; }\n"
                        + "      @Override public boolean requireNoArgConstructor() { return true; }\n"
                        + "    }};\n"
                        + "  }\n"
                        + "  @Override public Runner runner(String[] args, String[] remoteArgs, final ClassLoader cl) {\n"
                        + "    return new Runner() {\n"
                        + "      @Override public Task[] tasks(TaskDef[] defs) {\n"
                        + "        Task[] out = new Task[defs.length];\n"
                        + "        for (int i = 0; i < defs.length; i++) {\n"
                        + "          final TaskDef def = defs[i];\n"
                        + "          out[i] = new Task() {\n"
                        + "            @Override public Task[] execute(EventHandler eh, Logger[] loggers) {\n"
                        + "              try {\n"
                        + "                Class<?> cls = Class.forName(def.fullyQualifiedName(), true, cl);\n"
                        + "                MockBaseSuite inst = (MockBaseSuite) cls.getDeclaredConstructor().newInstance();\n"
                        + "                inst.runSuite();\n"
                        + "                eh.handle(new Event() {\n"
                        + "                  @Override public Status status() { return Status.Success; }\n"
                        + "                  @Override public OptionalThrowable throwable() { return new OptionalThrowable(); }\n"
                        + "                });\n"
                        + "              } catch (final Throwable t) {\n"
                        + "                eh.handle(new Event() {\n"
                        + "                  @Override public Status status() { return Status.Failure; }\n"
                        + "                  @Override public OptionalThrowable throwable() { return new OptionalThrowable(t); }\n"
                        + "                });\n"
                        + "              }\n"
                        + "              return new Task[0];\n"
                        + "            }\n"
                        + "          };\n"
                        + "        }\n"
                        + "        return out;\n"
                        + "      }\n"
                        + "      @Override public String done() { return \"\"; }\n"
                        + "    };\n"
                        + "  }\n"
                        + "}\n");

        compileJavaSources(srcDir, classesDir, sources);

        try (URLClassLoader sbtLoader = new URLClassLoader(
                new URL[]{classesDir.toUri().toURL()},
                Wave34RuntimeAndRunnersTest.class.getClassLoader())) {
            assertTrue(SbtFrameworkInvoker.isSbtTestingAvailable(sbtLoader));
            Object framework = Class.forName("mocksbt.MockSbtFramework", true, sbtLoader)
                    .getDeclaredConstructor().newInstance();
            Class<?> passingSuite = Class.forName("mocksbt.MockPassingSuite", true, sbtLoader);
            Class<?> failingSuite = Class.forName("mocksbt.MockFailingSuite", true, sbtLoader);

            boolean ran = SbtFrameworkInvoker.tryRun(
                    passingSuite, null, Collections.singletonList(framework));
            assertTrue(ran);
            assertEquals(1, passingSuite.getField("runs").getInt(null));

            AssertionError err = assertThrows(AssertionError.class, () ->
                    SbtFrameworkInvoker.tryRun(
                            failingSuite, "failCase", Collections.singletonList(framework)));
            assertEquals("sbt failure boom", err.getMessage());
        }
    }

    // =========================================================================
    // 5. RewindAotTransformer + ThreadUtil Exemption + Lifecycle Hook Tests
    // =========================================================================

    @Test
    void aotTransformerDirectoryAndJar(@TempDir Path tempDir) throws Exception {
        Path srcDir = tempDir.resolve("aot-src");
        Path inDir = tempDir.resolve("in-classes");
        Path outDir = tempDir.resolve("out-classes");
        Files.createDirectories(srcDir);
        Files.createDirectories(inDir);

        Map<String, String> sources = new LinkedHashMap<String, String>();
        sources.put("com/example/AotSample.java",
                "package com.example;\n"
                        + "public class AotSample {\n"
                        + "  private int value;\n"
                        + "  public synchronized int increment(int delta) {\n"
                        + "    value += delta;\n"
                        + "    return value;\n"
                        + "  }\n"
                        + "}\n");
        compileJavaSources(srcDir, inDir, sources);

        RewindAotTransformer.AotResult dirRes = RewindAotTransformer.transformDirectory(inDir, outDir);
        assertEquals(1, dirRes.classesScanned);
        assertTrue(dirRes.classesTransformed >= 1);

        Path transformedClass = outDir.resolve("com/example/AotSample.class");
        assertTrue(Files.exists(transformedClass));
        byte[] transformedBytes = Files.readAllBytes(transformedClass);
        assertTrue(callsHookOwner(transformedBytes, "dev/rewind/rt/RewindHooks"));

        try (URLClassLoader outLoader = new URLClassLoader(
                new URL[]{outDir.toUri().toURL()},
                Wave34RuntimeAndRunnersTest.class.getClassLoader())) {
            Class<?> cls = Class.forName("com.example.AotSample", true, outLoader);
            Object instance = cls.getDeclaredConstructor().newInstance();
            int res = ((Integer) cls.getMethod("increment", int.class).invoke(instance, Integer.valueOf(5))).intValue();
            assertEquals(5, res);
        }

        Path inJar = tempDir.resolve("in.jar");
        Path outJar = tempDir.resolve("out.jar");
        try (JarOutputStream jos = new JarOutputStream(Files.newOutputStream(inJar))) {
            jos.putNextEntry(new JarEntry("com/example/AotSample.class"));
            jos.write(Files.readAllBytes(inDir.resolve("com/example/AotSample.class")));
            jos.closeEntry();
            jos.putNextEntry(new JarEntry("meta.txt"));
            jos.write("aot-resource".getBytes(StandardCharsets.UTF_8));
            jos.closeEntry();
        }

        RewindAotTransformer.AotResult jarRes = RewindAotTransformer.transformJar(inJar, outJar);
        assertEquals(1, jarRes.classesScanned);
        assertTrue(jarRes.classesTransformed >= 1);
        assertEquals(1, jarRes.resourcesCopied);
        assertTrue(Files.exists(outJar));

        try (JarFile jf = new JarFile(outJar.toFile())) {
            JarEntry classEntry = jf.getJarEntry("com/example/AotSample.class");
            assertNotNull(classEntry);
            byte[] jarClassBytes = readAllStreamBytes(jf.getInputStream(classEntry));
            assertTrue(callsHookOwner(jarClassBytes, "dev/rewind/rt/RewindHooks"));
        }

        try (URLClassLoader jarLoader = new URLClassLoader(
                new URL[]{outJar.toUri().toURL()},
                Wave34RuntimeAndRunnersTest.class.getClassLoader())) {
            Class<?> cls = Class.forName("com.example.AotSample", true, jarLoader);
            Object instance = cls.getDeclaredConstructor().newInstance();
            int res = ((Integer) cls.getMethod("increment", int.class).invoke(instance, Integer.valueOf(7))).intValue();
            assertEquals(7, res);
        }
    }

    public static final class DummyRunnerTarget {
    }

    @Test
    void threadUtilExemptionAndFrameworkLifecycleHooks() throws Exception {
        ClassLoader baseLoader = Wave34RuntimeAndRunnersTest.class.getClassLoader();
        RewindClassTransformer transformer = new RewindClassTransformer(
                Collections.<String>emptySet(), "", "");

        // 1. ThreadUtil and ThreadUtil$ThreadFactoryImpl are NOT excluded; other org/testng/internal/* ARE excluded.
        byte[] threadUtilBytes = generateSynchronizedClassBytes("org/testng/internal/thread/ThreadUtil");
        byte[] threadFactoryBytes = generateSynchronizedClassBytes(
                "org/testng/internal/thread/ThreadUtil$ThreadFactoryImpl");
        byte[] excludedTestngBytes = generateSynchronizedClassBytes(
                "org/testng/internal/SomeExcludedHelper");

        assertNotNull(transformer.transform(
                baseLoader, "org/testng/internal/thread/ThreadUtil", null, null, threadUtilBytes));
        assertNotNull(transformer.transform(
                baseLoader, "org/testng/internal/thread/ThreadUtil$ThreadFactoryImpl", null, null, threadFactoryBytes));
        assertNull(transformer.transform(
                baseLoader, "org/testng/internal/SomeExcludedHelper", null, null, excludedTestngBytes));

        // 2. ParentRunner transformation injects onParentRunnerRunLeafEnter / Exit without VerifyError.
        byte[] parentRunnerRaw;
        try (InputStream is = ParentRunner.class.getResourceAsStream("/org/junit/runners/ParentRunner.class")) {
            assertNotNull(is);
            parentRunnerRaw = readAllStreamBytes(is);
        }
        final byte[] parentRunnerTransformed = transformer.transform(
                ParentRunner.class.getClassLoader(),
                "org/junit/runners/ParentRunner",
                null,
                null,
                parentRunnerRaw);
        assertNotNull(parentRunnerTransformed);
        assertTrue(methodCallsHook(
                parentRunnerTransformed, "runLeaf", "dev/rewind/rt/RewindHooks", "onParentRunnerRunLeafEnter"));
        assertTrue(methodCallsHook(
                parentRunnerTransformed, "runLeaf", "dev/rewind/rt/RewindHooks", "onParentRunnerRunLeafExit"));

        final String stubInternalName = "com/example/HookedParentRunnerStub";
        final byte[] stubBytes = generateParentRunnerStubBytes(stubInternalName);
        ClassLoader childFirstLoader = new ClassLoader(baseLoader) {
            @Override
            protected Class<?> loadClass(String name, boolean resolve) throws ClassNotFoundException {
                synchronized (getClassLoadingLock(name)) {
                    Class<?> loaded = findLoadedClass(name);
                    if (loaded != null) {
                        return loaded;
                    }
                    if ("org.junit.runners.ParentRunner".equals(name)) {
                        Class<?> c = defineClass(name, parentRunnerTransformed, 0, parentRunnerTransformed.length);
                        if (resolve) {
                            resolveClass(c);
                        }
                        return c;
                    }
                    if (name.startsWith("org.junit.runners.ParentRunner$")) {
                        try (InputStream is = ParentRunner.class.getResourceAsStream(
                                "/" + name.replace('.', '/') + ".class")) {
                            if (is != null) {
                                byte[] raw = readAllStreamBytes(is);
                                Class<?> c = defineClass(name, raw, 0, raw.length);
                                if (resolve) {
                                    resolveClass(c);
                                }
                                return c;
                            }
                        } catch (IOException ignored) {
                        }
                    }
                    if ("com.example.HookedParentRunnerStub".equals(name)) {
                        Class<?> c = defineClass(name, stubBytes, 0, stubBytes.length);
                        if (resolve) {
                            resolveClass(c);
                        }
                        return c;
                    }
                    return super.loadClass(name, resolve);
                }
            }
        };

        long leafCountBefore = RewindHooks.getParentRunnerRunLeafHookCount();
        Class<?> stubCls = Class.forName("com.example.HookedParentRunnerStub", true, childFirstLoader);
        Object stub = stubCls.getConstructor(Class.class).newInstance(DummyRunnerTarget.class);
        Statement noOpStmt = new Statement() {
            @Override
            public void evaluate() {
            }
        };
        stubCls.getMethod("callRunLeaf", Statement.class, Description.class, RunNotifier.class)
                .invoke(stub, noOpStmt, Description.EMPTY, new RunNotifier());
        assertEquals(leafCountBefore + 1L, RewindHooks.getParentRunnerRunLeafHookCount());

        // 3. TestEngine implementation transformation injects onTestEngineExecuteEnter / Exit without VerifyError.
        String engineInternal = "com/example/DummyTestEngine";
        byte[] engineRaw = generateTestEngineBytes(engineInternal);
        byte[] engineTransformed = transformer.transform(
                baseLoader, engineInternal, null, null, engineRaw);
        assertNotNull(engineTransformed);
        assertTrue(methodCallsHook(
                engineTransformed, "execute", "dev/rewind/rt/RewindHooks", "onTestEngineExecuteEnter"));
        assertTrue(methodCallsHook(
                engineTransformed, "execute", "dev/rewind/rt/RewindHooks", "onTestEngineExecuteExit"));

        long engineCountBefore = RewindHooks.getTestEngineExecuteHookCount();
        ByteArrayClassLoader engineLoader = new ByteArrayClassLoader(baseLoader);
        Class<?> engineCls = engineLoader.define("com.example.DummyTestEngine", engineTransformed);
        TestEngine engine = (TestEngine) engineCls.getDeclaredConstructor().newInstance();
        engine.execute((ExecutionRequest) null);
        assertEquals(engineCountBefore + 1L, RewindHooks.getTestEngineExecuteHookCount());
    }

    // =========================================================================
    // Helpers
    // =========================================================================

    private static final class ByteArrayClassLoader extends ClassLoader {
        ByteArrayClassLoader(ClassLoader parent) {
            super(parent);
        }

        Class<?> define(String binaryName, byte[] bytes) {
            return defineClass(binaryName, bytes, 0, bytes.length);
        }
    }

    private static void compileJavaSources(
            Path srcDir,
            Path classesDir,
            Map<String, String> relPathToSource
    ) throws IOException {
        List<Path> files = new ArrayList<Path>(relPathToSource.size());
        for (Map.Entry<String, String> entry : relPathToSource.entrySet()) {
            Path p = srcDir.resolve(entry.getKey());
            Files.createDirectories(p.getParent());
            Files.write(p, entry.getValue().getBytes(StandardCharsets.UTF_8));
            files.add(p);
        }
        JavaCompiler compiler = ToolProvider.getSystemJavaCompiler();
        assertNotNull(compiler, "JDK JavaCompiler must be available");
        ByteArrayOutputStream errBuf = new ByteArrayOutputStream();
        try (StandardJavaFileManager fm = compiler.getStandardFileManager(
                null, null, StandardCharsets.UTF_8)) {
            Iterable<? extends JavaFileObject> units = fm.getJavaFileObjectsFromPaths(files);
            List<String> opts = Arrays.asList(
                    "--release", "11",
                    "-g",
                    "-d", classesDir.toAbsolutePath().toString());
            boolean ok = compiler.getTask(
                    new OutputStreamWriter(errBuf, StandardCharsets.UTF_8),
                    fm,
                    null,
                    opts,
                    null,
                    units).call();
            assertTrue(ok, "Compilation failed:\n" + new String(errBuf.toByteArray(), StandardCharsets.UTF_8));
        }
    }

    private static byte[] readAllStreamBytes(InputStream in) throws IOException {
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        byte[] buf = new byte[4096];
        int n;
        while ((n = in.read(buf)) >= 0) {
            if (n > 0) {
                out.write(buf, 0, n);
            }
        }
        return out.toByteArray();
    }

    private static boolean callsHookOwner(byte[] classBytes, String owner) {
        ClassNode cn = new ClassNode();
        new ClassReader(classBytes).accept(cn, 0);
        for (MethodNode m : cn.methods) {
            for (AbstractInsnNode insn = m.instructions.getFirst(); insn != null; insn = insn.getNext()) {
                if (insn instanceof MethodInsnNode && owner.equals(((MethodInsnNode) insn).owner)) {
                    return true;
                }
            }
        }
        return false;
    }

    private static boolean methodCallsHook(
            byte[] classBytes, String methodName, String hookOwner, String hookMethod) {
        ClassNode cn = new ClassNode();
        new ClassReader(classBytes).accept(cn, 0);
        for (MethodNode m : cn.methods) {
            if (!methodName.equals(m.name)) {
                continue;
            }
            for (AbstractInsnNode insn = m.instructions.getFirst(); insn != null; insn = insn.getNext()) {
                if (insn instanceof MethodInsnNode) {
                    MethodInsnNode min = (MethodInsnNode) insn;
                    if (hookOwner.equals(min.owner) && hookMethod.equals(min.name)) {
                        return true;
                    }
                }
            }
        }
        return false;
    }

    private static byte[] generateSynchronizedClassBytes(String internalName) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(V11, ACC_PUBLIC, internalName, null, "java/lang/Object", null);

        MethodVisitor init = cw.visitMethod(ACC_PUBLIC, "<init>", "()V", null, null);
        init.visitCode();
        init.visitVarInsn(ALOAD, 0);
        init.visitMethodInsn(INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        init.visitInsn(RETURN);
        init.visitMaxs(0, 0);
        init.visitEnd();

        MethodVisitor work = cw.visitMethod(ACC_PUBLIC | ACC_SYNCHRONIZED, "work", "()V", null, null);
        work.visitCode();
        work.visitInsn(RETURN);
        work.visitMaxs(0, 0);
        work.visitEnd();

        cw.visitEnd();
        return cw.toByteArray();
    }

    private static byte[] generateParentRunnerStubBytes(String internalName) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(V11, ACC_PUBLIC, internalName, null, "org/junit/runners/ParentRunner", null);

        MethodVisitor init = cw.visitMethod(
                ACC_PUBLIC, "<init>", "(Ljava/lang/Class;)V", null,
                new String[]{"org/junit/runners/model/InitializationError"});
        init.visitCode();
        init.visitVarInsn(ALOAD, 0);
        init.visitVarInsn(ALOAD, 1);
        init.visitMethodInsn(
                INVOKESPECIAL, "org/junit/runners/ParentRunner", "<init>", "(Ljava/lang/Class;)V", false);
        init.visitInsn(RETURN);
        init.visitMaxs(0, 0);
        init.visitEnd();

        MethodVisitor getChildren = cw.visitMethod(
                ACC_PROTECTED, "getChildren", "()Ljava/util/List;", null, null);
        getChildren.visitCode();
        getChildren.visitMethodInsn(
                INVOKESTATIC, "java/util/Collections", "emptyList", "()Ljava/util/List;", false);
        getChildren.visitInsn(ARETURN);
        getChildren.visitMaxs(0, 0);
        getChildren.visitEnd();

        MethodVisitor describeChild = cw.visitMethod(
                ACC_PROTECTED, "describeChild", "(Ljava/lang/Object;)Lorg/junit/runner/Description;", null, null);
        describeChild.visitCode();
        describeChild.visitFieldInsn(
                GETSTATIC, "org/junit/runner/Description", "EMPTY", "Lorg/junit/runner/Description;");
        describeChild.visitInsn(ARETURN);
        describeChild.visitMaxs(0, 0);
        describeChild.visitEnd();

        MethodVisitor runChild = cw.visitMethod(
                ACC_PROTECTED, "runChild",
                "(Ljava/lang/Object;Lorg/junit/runner/notification/RunNotifier;)V", null, null);
        runChild.visitCode();
        runChild.visitInsn(RETURN);
        runChild.visitMaxs(0, 0);
        runChild.visitEnd();

        MethodVisitor callRunLeaf = cw.visitMethod(
                ACC_PUBLIC, "callRunLeaf",
                "(Lorg/junit/runners/model/Statement;Lorg/junit/runner/Description;Lorg/junit/runner/notification/RunNotifier;)V",
                null, null);
        callRunLeaf.visitCode();
        callRunLeaf.visitVarInsn(ALOAD, 0);
        callRunLeaf.visitVarInsn(ALOAD, 1);
        callRunLeaf.visitVarInsn(ALOAD, 2);
        callRunLeaf.visitVarInsn(ALOAD, 3);
        callRunLeaf.visitMethodInsn(
                INVOKEVIRTUAL, internalName, "runLeaf",
                "(Lorg/junit/runners/model/Statement;Lorg/junit/runner/Description;Lorg/junit/runner/notification/RunNotifier;)V",
                false);
        callRunLeaf.visitInsn(RETURN);
        callRunLeaf.visitMaxs(0, 0);
        callRunLeaf.visitEnd();

        cw.visitEnd();
        return cw.toByteArray();
    }

    private static byte[] generateTestEngineBytes(String internalName) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(V11, ACC_PUBLIC, internalName, null, "java/lang/Object",
                new String[]{"org/junit/platform/engine/TestEngine"});

        MethodVisitor init = cw.visitMethod(ACC_PUBLIC, "<init>", "()V", null, null);
        init.visitCode();
        init.visitVarInsn(ALOAD, 0);
        init.visitMethodInsn(INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        init.visitInsn(RETURN);
        init.visitMaxs(0, 0);
        init.visitEnd();

        MethodVisitor getId = cw.visitMethod(ACC_PUBLIC, "getId", "()Ljava/lang/String;", null, null);
        getId.visitCode();
        getId.visitLdcInsn("dummy-engine");
        getId.visitInsn(ARETURN);
        getId.visitMaxs(0, 0);
        getId.visitEnd();

        MethodVisitor discover = cw.visitMethod(
                ACC_PUBLIC, "discover",
                "(Lorg/junit/platform/engine/EngineDiscoveryRequest;Lorg/junit/platform/engine/UniqueId;)Lorg/junit/platform/engine/TestDescriptor;",
                null, null);
        discover.visitCode();
        discover.visitInsn(ACONST_NULL);
        discover.visitInsn(ARETURN);
        discover.visitMaxs(0, 0);
        discover.visitEnd();

        MethodVisitor execute = cw.visitMethod(
                ACC_PUBLIC, "execute", "(Lorg/junit/platform/engine/ExecutionRequest;)V", null, null);
        execute.visitCode();
        execute.visitInsn(RETURN);
        execute.visitMaxs(0, 0);
        execute.visitEnd();

        cw.visitEnd();
        return cw.toByteArray();
    }
}
