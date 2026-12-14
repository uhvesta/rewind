package dev.rewind;

import dev.rewind.rt.EventLog;
import dev.rewind.rt.RewindAbortError;
import dev.rewind.rt.RewindCapsuleV2Recorder;
import dev.rewind.rt.RewindCompletableFuture;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindManifestRecorder;
import dev.rewind.rt.RewindReentrantLock;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindThread;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.nio.ByteBuffer;
import java.nio.channels.ServerSocketChannel;
import java.nio.channels.SocketChannel;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.security.MessageDigest;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.Date;
import java.util.Deque;
import java.util.List;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.Executor;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicLong;
import java.util.concurrent.atomic.AtomicReference;
import java.util.concurrent.locks.Condition;
import java.util.concurrent.locks.LockSupport;

import static org.junit.jupiter.api.Assertions.*;

@Timeout(60)
public class WaveFJvmRuntimeFixesTest {

    @FunctionalInterface
    private interface SessionBody {
        void run(RewindScheduler sched) throws Throwable;
    }

    private static RewindScheduler.SessionConfig baseConfig(Path runDir, long seed) {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        cfg.maxSteps = 100_000L;
        return cfg;
    }

    private static RewindScheduler.SessionResult runSession(
            RewindScheduler.SessionConfig cfg,
            SessionBody body
    ) throws Throwable {
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            body.run(sched);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertNotNull(res);
        }
        return null;
    }

    private static RewindScheduler.SessionResult runSessionReturningResult(
            RewindScheduler.SessionConfig cfg,
            SessionBody body
    ) throws Throwable {
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            body.run(sched);
        } catch (Throwable t) {
            err = t;
        }
        return sched.endSession(err);
    }

    private static String sha256Prefixed(String value) throws Exception {
        MessageDigest md = MessageDigest.getInstance("SHA-256");
        byte[] digest = md.digest(value.getBytes(StandardCharsets.UTF_8));
        StringBuilder sb = new StringBuilder("sha256:");
        for (byte b : digest) {
            sb.append(Character.forDigit((b >>> 4) & 0xF, 16));
            sb.append(Character.forDigit(b & 0xF, 16));
        }
        return sb.toString();
    }

    // -------------------------------------------------------------------------
    // 1. JVM-02: RewindManifestRecorder envRead / sysPropsRead redaction
    // -------------------------------------------------------------------------

    @Test
    void manifestRecorderHashesEnvAndSysPropsByDefaultAndRespectsAllowlistAndOptIn(@TempDir Path dir)
            throws Exception {
        String prevPlaintext = System.getProperty("rewind.manifest.plaintextEnv");
        System.clearProperty("rewind.manifest.plaintextEnv");
        try {
            Path redactedPath = dir.resolve("redacted-manifest.json");
            RewindManifestRecorder rec = new RewindManifestRecorder("run-redacted", dir, dir.resolve("run1"));
            rec.recordEnvRead("AWS_SECRET_ACCESS_KEY", "super-secret-value-xyz");
            rec.recordEnvRead("UNSET_SECRET_VAR", null);
            rec.recordEnvRead("TZ", "America/Los_Angeles");
            rec.recordEnvRead("LANG", "en_US.UTF-8");
            rec.recordEnvRead("LC_ALL", "C.UTF-8");
            rec.recordEnvRead("LC_CTYPE", "UTF-8");
            rec.recordEnvRead("JAVA_HOME", "/opt/jdk");

            rec.recordSysPropRead("db.password", "hunter2-secret");
            rec.recordSysPropRead("missing.prop", null);
            rec.recordSysPropRead("os.name", "Mac OS X");
            rec.recordSysPropRead("os.arch", "aarch64");
            rec.recordSysPropRead("os.version", "15.0");
            rec.recordSysPropRead("java.version", "17.0.1");
            rec.recordSysPropRead("java.vendor", "Eclipse Adoptium");
            rec.recordSysPropRead("file.encoding", "UTF-8");
            rec.recordSysPropRead("line.separator", "\n");
            rec.recordSysPropRead("path.separator", ":");
            rec.recordSysPropRead("user.timezone", "UTC");
            rec.recordSysPropRead("user.language", "en");
            rec.recordSysPropRead("user.country", "US");
            rec.writeToFile(redactedPath);

            String redactedJson = Files.readString(redactedPath, StandardCharsets.UTF_8);
            assertFalse(redactedJson.contains("super-secret-value-xyz"),
                    "Secret env value must never appear in plaintext by default");
            assertFalse(redactedJson.contains("hunter2-secret"),
                    "Secret sysprop value must never appear in plaintext by default");
            assertTrue(redactedJson.contains("\"AWS_SECRET_ACCESS_KEY\": \""
                    + sha256Prefixed("super-secret-value-xyz") + "\""));
            assertTrue(redactedJson.contains("\"UNSET_SECRET_VAR\": null"));
            assertTrue(redactedJson.contains("\"db.password\": \""
                    + sha256Prefixed("hunter2-secret") + "\""));
            assertTrue(redactedJson.contains("\"missing.prop\": null"));

            // Safe allowlisted keys stay plaintext
            assertTrue(redactedJson.contains("\"TZ\": \"America/Los_Angeles\""));
            assertTrue(redactedJson.contains("\"LANG\": \"en_US.UTF-8\""));
            assertTrue(redactedJson.contains("\"LC_ALL\": \"C.UTF-8\""));
            assertTrue(redactedJson.contains("\"LC_CTYPE\": \"UTF-8\""));
            assertTrue(redactedJson.contains("\"JAVA_HOME\": \"/opt/jdk\""));
            assertTrue(redactedJson.contains("\"os.name\": \"Mac OS X\""));
            assertTrue(redactedJson.contains("\"os.arch\": \"aarch64\""));
            assertTrue(redactedJson.contains("\"os.version\": \"15.0\""));
            assertTrue(redactedJson.contains("\"java.version\": \"17.0.1\""));
            assertTrue(redactedJson.contains("\"java.vendor\": \"Eclipse Adoptium\""));
            assertTrue(redactedJson.contains("\"file.encoding\": \"UTF-8\""));
            assertTrue(redactedJson.contains("\"line.separator\": \"\\n\""));
            assertTrue(redactedJson.contains("\"path.separator\": \":\""));
            assertTrue(redactedJson.contains("\"user.timezone\": \"UTC\""));
            assertTrue(redactedJson.contains("\"user.language\": \"en\""));
            assertTrue(redactedJson.contains("\"user.country\": \"US\""));

            // Explicit opt-in via -Drewind.manifest.plaintextEnv=true
            System.setProperty("rewind.manifest.plaintextEnv", "true");
            Path plainPath = dir.resolve("plaintext-manifest.json");
            RewindManifestRecorder plainRec = new RewindManifestRecorder("run-plain", dir, dir.resolve("run2"));
            plainRec.recordEnvRead("AWS_SECRET_ACCESS_KEY", "super-secret-value-xyz");
            plainRec.recordSysPropRead("db.password", "hunter2-secret");
            plainRec.recordSysPropRead("missing.prop", null);
            plainRec.writeToFile(plainPath);

            String plainJson = Files.readString(plainPath, StandardCharsets.UTF_8);
            assertTrue(plainJson.contains("\"AWS_SECRET_ACCESS_KEY\": \"super-secret-value-xyz\""));
            assertTrue(plainJson.contains("\"db.password\": \"hunter2-secret\""));
            assertTrue(plainJson.contains("\"missing.prop\": null"));
        } finally {
            if (prevPlaintext == null) {
                System.clearProperty("rewind.manifest.plaintextEnv");
            } else {
                System.setProperty("rewind.manifest.plaintextEnv", prevPlaintext);
            }
        }
    }

    // -------------------------------------------------------------------------
    // 2. JVM-03: RewindThread exemption & unmanaged caller in startThread
    // -------------------------------------------------------------------------

    @Test
    void cleanerNamedRewindThreadIsManagedWhileLoggingDaemonAndBypassedThreadsRemainExempt(@TempDir Path dir)
            throws Throwable {
        Method isJvmInternalObj = RewindScheduler.class.getDeclaredMethod("isJvmInternalThreadObj", Thread.class);
        isJvmInternalObj.setAccessible(true);

        RewindThread userCleanerNamed = new RewindThread(() -> {}, "Cleaner-worker");
        assertFalse((Boolean) isJvmInternalObj.invoke(null, userCleanerNamed),
                "User-constructed RewindThread named Cleaner-worker must not be treated as JVM internal");

        RewindThread userCleanerDaemon = new RewindThread(() -> {}, "Cleaner-0");
        userCleanerDaemon.setDaemon(true);
        assertFalse((Boolean) isJvmInternalObj.invoke(null, userCleanerDaemon));

        RewindThread logbackRewindDaemon = new RewindThread(() -> {}, "logback-1");
        logbackRewindDaemon.setDaemon(true);
        assertFalse((Boolean) isJvmInternalObj.invoke(null, logbackRewindDaemon));

        RewindThread bypassedCleaner = new RewindThread(() -> {}, "Cleaner-worker");
        bypassedCleaner.setInternalJvmBypass(true);
        assertTrue((Boolean) isJvmInternalObj.invoke(null, bypassedCleaner));

        RewindThread runtimeInternal = new RewindThread(() -> {}, "rewind-watchdog");
        assertFalse((Boolean) isJvmInternalObj.invoke(null, runtimeInternal),
                "Unregistered RewindThread named rewind-watchdog must not bypass scheduling by name alone (Wave H JVM-04)");
        runtimeInternal.setInternalJvmBypass(true);
        assertTrue((Boolean) isJvmInternalObj.invoke(null, runtimeInternal),
                "Explicitly bypassed RewindThread must be treated as internal");

        RewindThread poolWorker = new RewindThread(() -> {}, "rewind-pool-1");
        assertFalse((Boolean) isJvmInternalObj.invoke(null, poolWorker));

        Thread logbackSpoof = new Thread(() -> {}, "logback-7");
        logbackSpoof.setDaemon(true);
        assertFalse((Boolean) isJvmInternalObj.invoke(null, logbackSpoof),
                "Uncorroborated plain Thread named logback-7 must not be exempted by name alone (Wave J J-JVM-02)");

        Thread log4jSpoof = new Thread(() -> {}, "Log4j2-TF-1-AsyncLogger");
        log4jSpoof.setDaemon(true);
        assertFalse((Boolean) isJvmInternalObj.invoke(null, log4jSpoof),
                "Uncorroborated plain Thread named Log4j2-TF-1-AsyncLogger must not be exempted by name alone (Wave J J-JVM-02)");

        org.apache.logging.log4j.core.util.Log4jThread log4jReal =
                new org.apache.logging.log4j.core.util.Log4jThread(() -> {}, "TF-1-AsyncLogger");
        log4jReal.setDaemon(true);
        assertEquals("Log4j2-TF-1-AsyncLogger", log4jReal.getName());
        assertTrue((Boolean) isJvmInternalObj.invoke(null, log4jReal),
                "Corroborated Log4jThread daemon must remain exempted");

        // User-constructed RewindThread named "Cleaner-worker" is actually scheduled & managed
        Path runDir = dir.resolve("cleaner-worker-managed");
        RewindScheduler.SessionConfig cfg = baseConfig(runDir, 101L);
        AtomicBoolean cleanerRan = new AtomicBoolean(false);
        AtomicReference<Thread> observedActiveThread = new AtomicReference<>();
        RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
            RewindThread cleaner = new RewindThread(() -> {
                RewindHooks.onStep("WaveF", "WaveF.java", 10, "line");
                observedActiveThread.set(sched.getActiveJavaThread());
                cleanerRan.set(true);
            }, "Cleaner-worker");
            cleaner.start();
            RewindHooks.threadJoin(cleaner, "WaveF.java", 12);
        });

        assertEquals("pass", res.status);
        assertTrue(cleanerRan.get());
        assertNotNull(observedActiveThread.get());
        assertEquals("Cleaner-worker", observedActiveThread.get().getName());
        assertEquals(0, res.unmanagedThreadsObserved);
        List<EventLog.CanonicalEvent> events = EventLog.readAll(runDir.resolve("events.jsonl"));
        assertTrue(events.stream().anyMatch(e -> e.kind == EventLog.EventKind.THREAD_START),
                "Cleaner-worker RewindThread must be registered and emit THREAD_START");
    }

    @Test
    void unmanagedCallerStartingRewindThreadNeverLeavesChildNew(@TempDir Path dir) throws Throwable {
        // Under IGNORE policy, requireManagedThreadLocked() returns null for unmanaged caller;
        // startThread must record unmanaged observation and still invoke actualStart.run().
        RewindScheduler.SessionConfig ignoreCfg = baseConfig(dir.resolve("unmanaged-ignore-start"), 102L);
        ignoreCfg.unmanagedPolicy = RewindScheduler.UnmanagedThreadPolicy.IGNORE;

        AtomicBoolean childRan = new AtomicBoolean(false);
        AtomicReference<Thread.State> childStateBeforeJoin = new AtomicReference<>();
        AtomicReference<Throwable> callerErr = new AtomicReference<>();

        RewindScheduler.SessionResult ignoreRes = runSessionReturningResult(ignoreCfg, sched -> {
            Thread rogueStarter = new Thread(() -> {
                try {
                    RewindThread child = new RewindThread(() -> childRan.set(true), "ignored-caller-child");
                    child.start();
                    childStateBeforeJoin.set(child.getState());
                    child.join(5_000L);
                } catch (Throwable t) {
                    callerErr.set(t);
                }
            }, "rogue-ignore-starter");
            rogueStarter.start();
            rogueStarter.join(5_000L);
        });

        assertNull(callerErr.get());
        assertEquals("pass", ignoreRes.status);
        assertNotEquals(Thread.State.NEW, childStateBeforeJoin.get(),
                "Child RewindThread must never remain in NEW state");
        assertTrue(childRan.get(), "Child RewindThread started by unmanaged IGNORE caller must execute");
        assertTrue(ignoreRes.unmanagedThreadsObserved >= 1);
        assertTrue(ignoreRes.unmanagedThreadNames.contains("rogue-ignore-starter"));

        // Under failOnUnmanaged, unmanaged caller starting RewindThread fails cleanly with unmanaged_error
        RewindScheduler.SessionConfig failCfg = baseConfig(dir.resolve("unmanaged-fail-start"), 103L);
        failCfg.failOnUnmanaged = true;
        AtomicBoolean sawAbort = new AtomicBoolean(false);
        RewindScheduler.SessionResult failRes = runSessionReturningResult(failCfg, sched -> {
            Thread rogueStarter = new Thread(() -> {
                try {
                    RewindThread child = new RewindThread(() -> {}, "fail-caller-child");
                    child.start();
                } catch (RewindAbortError err) {
                    if ("unmanaged_thread".equals(err.getFailureKind())) {
                        sawAbort.set(true);
                    }
                }
            }, "rogue-fail-starter");
            rogueStarter.start();
            rogueStarter.join(5_000L);
        });

        assertTrue(sawAbort.get());
        assertEquals("unmanaged_error", failRes.status);
        assertTrue(failRes.unmanagedThreadNames.contains("rogue-fail-starter"));
    }

    // -------------------------------------------------------------------------
    // 3. JVM-07: RewindCapsuleV2Recorder seqlock prevents torn sync-ring snapshots
    // -------------------------------------------------------------------------

    @Test
    void capsuleV2SyncRingSnapshotNeverObservesTornSlotsUnderConcurrentWrap() throws Exception {
        RewindCapsuleV2Recorder.resetForTest();
        RewindCapsuleV2Recorder.setEnabled(true);
        try {
            final int totalWrites = 40_000;
            final AtomicBoolean writerDone = new AtomicBoolean(false);
            final AtomicReference<Throwable> failure = new AtomicReference<>();
            final AtomicLong writerTid = new AtomicLong(-1L);

            Thread writer = new Thread(() -> {
                writerTid.set(Thread.currentThread().getId());
                try {
                    for (int i = 1; i <= totalWrites; i++) {
                        // Distinct correlated tuple: resourceId encodes siteId and opKind
                        RewindCapsuleV2Recorder.SyncOpKind kind = (i & 1) == 0
                                ? RewindCapsuleV2Recorder.SyncOpKind.LOCK
                                : RewindCapsuleV2Recorder.SyncOpKind.UNLOCK;
                        long resourceId = ((long) i << 8) | (kind.code() & 0xFFL);
                        int siteId = i * 31;
                        RewindCapsuleV2Recorder.recordSync(kind, resourceId, siteId);
                    }
                } catch (Throwable t) {
                    failure.set(t);
                } finally {
                    writerDone.set(true);
                }
            }, "sync-ring-writer");

            writer.start();
            while (!writerDone.get() && failure.get() == null) {
                List<RewindCapsuleV2Recorder.SyncRingEntry> snap = RewindCapsuleV2Recorder.snapshotSyncEntries();
                long prevClock = -1L;
                for (RewindCapsuleV2Recorder.SyncRingEntry entry : snap) {
                    if (entry.threadId == writerTid.get()) {
                        int seqNum = (int) (entry.resourceId >>> 8);
                        byte expectedCode = (byte) (entry.resourceId & 0xFFL);
                        assertEquals(expectedCode, entry.opKind.code(),
                                "Torn sync-ring entry: opKind mismatched resourceId");
                        assertEquals(seqNum * 31, entry.siteId,
                                "Torn sync-ring entry: siteId mismatched resourceId");
                        assertEquals(seqNum, entry.lamportClock,
                                "Torn sync-ring entry: lamportClock mismatched resourceId");
                        assertTrue(entry.lamportClock > prevClock,
                                "Ring entries must be strictly ordered without out-of-window wrap tears");
                        prevClock = entry.lamportClock;
                    }
                }
            }
            writer.join(10_000L);
            assertNull(failure.get());

            // Also verify an odd inFlightSeq (simulated mid-write ring) is skipped rather than torn or hung
            RewindCapsuleV2Recorder.recordSync(RewindCapsuleV2Recorder.SyncOpKind.LOCK, 0x1234L, 77);
            Field allRingsField = RewindCapsuleV2Recorder.class.getDeclaredField("ALL_RINGS");
            allRingsField.setAccessible(true);
            @SuppressWarnings("unchecked")
            Iterable<Object> rings = (Iterable<Object>) allRingsField.get(null);
            Object myRing = null;
            Field threadIdField = null;
            Field inFlightField = null;
            long selfId = Thread.currentThread().getId();
            for (Object r : rings) {
                if (threadIdField == null) {
                    threadIdField = r.getClass().getDeclaredField("threadId");
                    threadIdField.setAccessible(true);
                    inFlightField = r.getClass().getDeclaredField("inFlightSeq");
                    inFlightField.setAccessible(true);
                }
                if (threadIdField.getLong(r) == selfId) {
                    myRing = r;
                    break;
                }
            }
            assertNotNull(myRing);
            AtomicLong inFlightSeq = (AtomicLong) inFlightField.get(myRing);
            long before = inFlightSeq.get();
            assertEquals(0L, before & 1L, "inFlightSeq must be even outside recordSync");
            inFlightSeq.incrementAndGet(); // force odd (mid-write)
            try {
                List<RewindCapsuleV2Recorder.SyncRingEntry> snap = RewindCapsuleV2Recorder.snapshotSyncEntries();
                for (RewindCapsuleV2Recorder.SyncRingEntry e : snap) {
                    assertNotEquals(selfId, e.threadId,
                            "Odd inFlightSeq ring must be skipped instead of returning torn slots");
                }
            } finally {
                inFlightSeq.incrementAndGet(); // restore even
            }
        } finally {
            RewindCapsuleV2Recorder.resetForTest();
        }
    }

    // -------------------------------------------------------------------------
    // 4. JVM-09: RewindCompletableFuture skips callbacks when child is done/cancelled
    // -------------------------------------------------------------------------

    @Test
    void completableFutureSkipsCallbacksWhenDependentChildAlreadyCancelledOrCompleted(@TempDir Path dir)
            throws Throwable {
        RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("cf-cancelled-child"), 104L);
        AtomicInteger callbackInvocations = new AtomicInteger(0);
        AtomicInteger queuedAsyncInvocations = new AtomicInteger(0);

        RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
            // 1) Synchronous stages cancelled before parent completes
            RewindCompletableFuture<String> p1 = new RewindCompletableFuture<>();
            CompletableFuture<String> fApply = p1.thenApply(s -> {
                callbackInvocations.incrementAndGet();
                return s + "!";
            });
            CompletableFuture<Void> fAccept = p1.thenAccept(s -> callbackInvocations.incrementAndGet());
            CompletableFuture<Void> fRun = p1.thenRun(callbackInvocations::incrementAndGet);
            CompletableFuture<String> fWhen = p1.whenComplete((v, ex) -> callbackInvocations.incrementAndGet());
            CompletableFuture<String> fHandle = p1.handle((v, ex) -> {
                callbackInvocations.incrementAndGet();
                return "handled";
            });
            CompletableFuture<String> fCompose = p1.thenCompose(s -> {
                callbackInvocations.incrementAndGet();
                return RewindHooks.cfCompletedFuture(s);
            });

            assertTrue(fApply.cancel(false));
            assertTrue(fAccept.cancel(false));
            assertTrue(fRun.cancel(false));
            assertTrue(fWhen.complete("preempted"));
            assertTrue(fHandle.cancel(false));
            assertTrue(fCompose.cancel(false));
            p1.complete("value");

            // 2) Exceptionally stages cancelled before parent completes exceptionally
            RewindCompletableFuture<String> pErr = new RewindCompletableFuture<>();
            CompletableFuture<String> fExc = pErr.exceptionally(ex -> {
                callbackInvocations.incrementAndGet();
                return "recovered";
            });
            CompletableFuture<String> fExcCompose = pErr.exceptionallyCompose(ex -> {
                callbackInvocations.incrementAndGet();
                return RewindHooks.cfCompletedFuture("recovered");
            });
            assertTrue(fExc.cancel(false));
            assertTrue(fExcCompose.cancel(false));
            pErr.completeExceptionally(new RuntimeException("boom"));

            // 3) Binary & Either stages cancelled before inputs complete
            RewindCompletableFuture<Integer> a = new RewindCompletableFuture<>();
            RewindCompletableFuture<Integer> b = new RewindCompletableFuture<>();
            CompletableFuture<Integer> fBoth = a.thenCombine(b, (x, y) -> {
                callbackInvocations.incrementAndGet();
                return x + y;
            });
            CompletableFuture<Void> fAcceptBoth = a.thenAcceptBoth(b, (x, y) -> callbackInvocations.incrementAndGet());
            CompletableFuture<Void> fRunBoth = a.runAfterBoth(b, callbackInvocations::incrementAndGet);
            CompletableFuture<Integer> fEither = a.applyToEither(b, x -> {
                callbackInvocations.incrementAndGet();
                return x;
            });
            CompletableFuture<Void> fAcceptEither = a.acceptEither(b, x -> callbackInvocations.incrementAndGet());
            CompletableFuture<Void> fRunEither = a.runAfterEither(b, callbackInvocations::incrementAndGet);

            assertTrue(fBoth.cancel(false));
            assertTrue(fAcceptBoth.cancel(false));
            assertTrue(fRunBoth.cancel(false));
            assertTrue(fEither.cancel(false));
            assertTrue(fAcceptEither.cancel(false));
            assertTrue(fRunEither.cancel(false));
            a.complete(1);
            b.complete(2);

            // 4) Async stage where child is cancelled after executor submission but before task execution
            Deque<Runnable> queue = new ArrayDeque<>();
            Executor manualExec = queue::addLast;
            RewindCompletableFuture<String> pAsync = new RewindCompletableFuture<>();
            CompletableFuture<String> fAsync = pAsync.thenApplyAsync(s -> {
                queuedAsyncInvocations.incrementAndGet();
                return s.toUpperCase();
            }, manualExec);
            pAsync.complete("hello");
            assertFalse(fAsync.isDone());
            assertTrue(fAsync.cancel(false));
            while (!queue.isEmpty()) {
                queue.removeFirst().run();
            }
        });

        assertEquals("pass", res.status);
        assertEquals(0, callbackInvocations.get(),
                "Cancelled/completed dependents must never invoke user lambdas");
        assertEquals(0, queuedAsyncInvocations.get(),
                "Async dependent cancelled after dispatch must not invoke user lambda");
    }

    // -------------------------------------------------------------------------
    // 5. JVM-10: Nonblocking scattering SocketChannel.read tcp_partial_read fault
    // -------------------------------------------------------------------------

    @Test
    void nonblockingScatteringReadRespectsTcpPartialReadAndRestoresLimits(@TempDir Path dir) throws Throwable {
        byte[] payload = "0123456789abcdef0123456789abcdef".getBytes(StandardCharsets.UTF_8);

        try (ServerSocketChannel server = ServerSocketChannel.open()) {
            server.bind(new InetSocketAddress(InetAddress.getLoopbackAddress(), 0));
            int port = ((InetSocketAddress) server.getLocalAddress()).getPort();

            Path runA = dir.resolve("scatter-partial-a");
            Path runB = dir.resolve("scatter-partial-b");
            long[] readCountsA = runNonblockingScatteringRead(server, port, payload, runA, 77L, true);
            long[] readCountsB = runNonblockingScatteringRead(server, port, payload, runB, 77L, true);

            assertEquals(readCountsA[0], readCountsB[0], "Partial read cap must be seed-deterministic");
            assertTrue(readCountsA[0] >= 1 && readCountsA[0] < 24,
                    "Expected partial scattering read < 24 bytes, got " + readCountsA[0]);

            List<EventLog.CanonicalEvent> eventsA = EventLog.readAll(runA.resolve("events.jsonl"));
            assertTrue(eventsA.stream().anyMatch(e ->
                            e.kind == EventLog.EventKind.EXTERNAL_IO && "socket.partial_read".equals(e.op)),
                    "Expected socket.partial_read telemetry event on scattering read");

            // Disabled: full 24 bytes read once available, zero partial_read telemetry
            Path runOff = dir.resolve("scatter-partial-off");
            long[] offCounts = runNonblockingScatteringRead(server, port, payload, runOff, 77L, false);
            assertEquals(24L, offCounts[0], "Expected full scattering read when fault disabled");
            List<EventLog.CanonicalEvent> eventsOff = EventLog.readAll(runOff.resolve("events.jsonl"));
            assertTrue(eventsOff.stream().noneMatch(e -> "socket.partial_read".equals(e.op)));
        }
    }

    private static long[] runNonblockingScatteringRead(
            ServerSocketChannel server,
            int port,
            byte[] payload,
            Path runDir,
            long seed,
            boolean enablePartialRead
    ) throws Throwable {
        RewindScheduler.SessionConfig cfg = baseConfig(runDir, seed);
        if (enablePartialRead) {
            cfg.faultInject = Collections.singletonList("tcp_partial_read");
        }
        long[] result = new long[1];
        RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
            try (SocketChannel client = SocketChannel.open(new InetSocketAddress(InetAddress.getLoopbackAddress(), port));
                 SocketChannel peer = server.accept()) {
                peer.write(ByteBuffer.wrap(payload));
                client.configureBlocking(false);

                // Include sentinel buffers outside [offset, offset+length) and two active buffers inside
                ByteBuffer untouchedHead = ByteBuffer.allocate(8);
                ByteBuffer b1 = ByteBuffer.allocate(16);
                b1.limit(12); // custom non-capacity limit to verify restoration
                ByteBuffer b2 = ByteBuffer.allocate(16);
                b2.limit(12); // totalRemaining = 24
                ByteBuffer untouchedTail = ByteBuffer.allocate(8);
                ByteBuffer[] bufs = new ByteBuffer[]{untouchedHead, b1, b2, untouchedTail};

                // Wait briefly on loopback until socket has bytes readable
                long n = 0L;
                for (int tries = 0; tries < 50 && n == 0L; tries++) {
                    if (enablePartialRead && tries == 0) {
                        // Verify single call emits partial read telemetry once bytes are ready;
                        // wait for readability via nonblocking peek/sleep only if 0 bytes arrived yet.
                    }
                    n = RewindHooks.socketChannelRead(client, bufs, 1, 2, "WaveF.java", 400);
                    if (n == 0L) {
                        Thread.sleep(2L);
                    }
                }
                result[0] = n;
                assertEquals(12, b1.limit(), "b1 limit must be restored in finally");
                assertEquals(12, b2.limit(), "b2 limit must be restored in finally");
                assertEquals(0, untouchedHead.position());
                assertEquals(8, untouchedHead.limit());
                assertEquals(0, untouchedTail.position());
                assertEquals(8, untouchedTail.limit());
            }
        });
        assertEquals("pass", res.status);
        return result;
    }

    // -------------------------------------------------------------------------
    // 6. JVM-11: LockSupport.park(blocker) + RewindHooks.lockSupportGetBlocker
    // -------------------------------------------------------------------------

    @Test
    void lockSupportGetBlockerReflectsVirtualParkBlockerAndClearsOnAllExitPaths(@TempDir Path dir)
            throws Throwable {
        Method m = RewindHooks.class.getMethod("lockSupportGetBlocker", Thread.class);
        assertEquals(Object.class, m.getReturnType());

        // Inactive / unmanaged fallback
        assertNull(RewindHooks.lockSupportGetBlocker(Thread.currentThread()));
        assertThrows(NullPointerException.class, () -> RewindHooks.lockSupportGetBlocker(null));

        RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("park-blocker"), 105L);
        Object blocker1 = new Object();
        Object blocker2 = new Object();
        Object blocker3 = new Object();
        AtomicReference<Object> observedParkedBlocker = new AtomicReference<>();
        AtomicReference<Object> observedNullBlocker = new AtomicReference<>(new Object());
        AtomicReference<Object> observedAfterUnpark = new AtomicReference<>(new Object());
        AtomicReference<Object> observedAfterImmediateExits = new AtomicReference<>(new Object());
        AtomicReference<Object> observedTimedBlocker = new AtomicReference<>();

        RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
            AtomicBoolean step1Parked = new AtomicBoolean(false);
            AtomicBoolean step2Parked = new AtomicBoolean(false);
            AtomicBoolean step3Parked = new AtomicBoolean(false);
            AtomicBoolean workerProceed = new AtomicBoolean(false);

            RewindThread worker = new RewindThread(() -> {
                // 1) Virtual park with blocker1
                step1Parked.set(true);
                RewindHooks.park(blocker1, "WaveF.java", 500);
                observedAfterUnpark.set(RewindHooks.lockSupportGetBlocker(Thread.currentThread()));

                // 2) Virtual park without blocker -> must return null (not internal turnCond)
                step2Parked.set(true);
                RewindHooks.park("WaveF.java", 505);

                // 3) Timed parkNanos with blocker2
                step3Parked.set(true);
                RewindHooks.parkNanos(blocker2, TimeUnit.SECONDS.toNanos(5L), "WaveF.java", 509);

                // 4) Immediate exits must always clear parkBlocker in finally
                RewindHooks.parkNanos(blocker3, 0L, "WaveF.java", 512);
                RewindHooks.parkUntil(blocker3, sched.currentTimeMillis() - 100L, "WaveF.java", 513);
                RewindHooks.unpark(Thread.currentThread(), "WaveF.java", 514);
                RewindHooks.park(blocker3, "WaveF.java", 515); // consumed permit immediately
                observedAfterImmediateExits.set(RewindHooks.lockSupportGetBlocker(Thread.currentThread()));
                workerProceed.set(true);
            }, "blocker-worker");

            worker.start();
            while (!step1Parked.get()) {
                RewindHooks.threadSleep(1L, "WaveF.java", 522);
            }
            // Wait a yield so worker actually blocks inside park(blocker1)
            RewindHooks.threadSleep(5L, "WaveF.java", 525);
            observedParkedBlocker.set(RewindHooks.lockSupportGetBlocker(worker));
            RewindHooks.unpark(worker, "WaveF.java", 527);

            while (!step2Parked.get()) {
                RewindHooks.threadSleep(1L, "WaveF.java", 530);
            }
            RewindHooks.threadSleep(5L, "WaveF.java", 532);
            observedNullBlocker.set(RewindHooks.lockSupportGetBlocker(worker));
            RewindHooks.unpark(worker, "WaveF.java", 534);

            while (!step3Parked.get()) {
                RewindHooks.threadSleep(1L, "WaveF.java", 537);
            }
            RewindHooks.threadSleep(5L, "WaveF.java", 539);
            observedTimedBlocker.set(RewindHooks.lockSupportGetBlocker(worker));
            RewindHooks.unpark(worker, "WaveF.java", 541);

            RewindHooks.threadJoin(worker, "WaveF.java", 543);
            assertTrue(workerProceed.get());
            assertNull(RewindHooks.lockSupportGetBlocker(worker));
        });

        assertEquals("pass", res.status);
        assertSame(blocker1, observedParkedBlocker.get());
        assertNull(observedNullBlocker.get(),
                "park() without blocker must report null, never internal scheduler ConditionObject");
        assertNull(observedAfterUnpark.get());
        assertSame(blocker2, observedTimedBlocker.get());
        assertNull(observedAfterImmediateExits.get());

        // Fallback to real LockSupport.getBlocker for unmanaged thread outside/inside session
        Object realBlocker = new Object();
        CountDownLatch started = new CountDownLatch(1);
        Thread rawParked = new Thread(() -> {
            started.countDown();
            LockSupport.park(realBlocker);
        }, "raw-parked-blocker");
        rawParked.start();
        assertTrue(started.await(5, TimeUnit.SECONDS));
        long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5);
        while (RewindHooks.lockSupportGetBlocker(rawParked) != realBlocker && System.nanoTime() < deadline) {
            Thread.sleep(2L);
        }
        assertSame(realBlocker, RewindHooks.lockSupportGetBlocker(rawParked));
        LockSupport.unpark(rawParked);
        rawParked.join(5_000L);
    }

    // -------------------------------------------------------------------------
    // 7. JVM-12: conditionAwait with timed && timeoutNs <= 0L releases/reacquires lock
    // -------------------------------------------------------------------------

    @Test
    void conditionAwaitZeroOrNegativeTimeoutReleasesAndReacquiresLock(@TempDir Path dir) throws Throwable {
        // Test both fair lock under PCT (contender queued in waiters MUST acquire before await returns)
        // and non-fair lock under WAKEUP seed=0 (handoff wakes contender during cond.await.expired)
        for (int variant = 0; variant < 6; variant++) {
            final int varIdx = variant;
            final int mode = varIdx % 3;
            final boolean fair = varIdx < 3;
            RewindScheduler.SessionConfig cfg = baseConfig(
                    dir.resolve("cond-zero-timeout-" + varIdx), fair ? (106L + mode) : 0L);
            cfg.strategy = fair ? RewindScheduler.Strategy.PCT : RewindScheduler.Strategy.WAKEUP;

            AtomicBoolean contenderAcquired = new AtomicBoolean(false);
            AtomicInteger sharedValue = new AtomicInteger(0);
            AtomicInteger observedInAwaiter = new AtomicInteger(0);
            AtomicInteger holdCountAfterAwait = new AtomicInteger(0);
            AtomicBoolean awaitResult = new AtomicBoolean(true);

            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                RewindReentrantLock lock = new RewindReentrantLock(fair);
                Condition cond = lock.newCondition();

                RewindThread contender = new RewindThread(() -> {
                    lock.lock();
                    try {
                        contenderAcquired.set(true);
                        sharedValue.set(42);
                    } finally {
                        lock.unlock();
                    }
                }, "lock-contender-" + varIdx);

                lock.lock();
                lock.lock(); // reentrant holdCount == 2
                try {
                    contender.start();
                    // Yield so contender runs and queues on lock.lock() while we hold it
                    RewindHooks.threadSleep(5L, "WaveF.java", 600);

                    boolean signaled;
                    if (mode == 0) {
                        signaled = cond.await(0L, TimeUnit.MILLISECONDS);
                    } else if (mode == 1) {
                        long rem = cond.awaitNanos(-5L);
                        assertTrue(rem <= 0L);
                        signaled = false;
                    } else {
                        signaled = cond.awaitUntil(new Date(sched.currentTimeMillis() - 1000L));
                    }
                    awaitResult.set(signaled);
                    observedInAwaiter.set(sharedValue.get());
                    holdCountAfterAwait.set(lock.getHoldCount());
                } finally {
                    lock.unlock();
                    lock.unlock();
                }
                RewindHooks.threadJoin(contender, "WaveF.java", 620);
            });

            assertEquals("pass", res.status, "Variant " + variant + " failed: " + res.status);
            assertFalse(awaitResult.get(), "Zero/expired timeout conditionAwait must return false");
            assertTrue(contenderAcquired.get(),
                    "Variant " + variant + ": contender must be able to acquire lock during await(<=0)");
            assertEquals(42, observedInAwaiter.get(),
                    "Variant " + variant + ": awaiter must observe contender write after reacquiring lock");
            assertEquals(2, holdCountAfterAwait.get(),
                    "Variant " + variant + ": reentrant holdCount must be preserved after reacquisition");
        }
    }
}
