package dev.rewind.rt;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

import java.io.IOException;
import java.io.OutputStream;
import java.lang.reflect.Field;
import java.nio.file.Path;
import java.util.concurrent.TimeUnit;

import static org.junit.jupiter.api.Assertions.*;

/**
 * A2:REP-08 (F-SYNC-47): a failed write of schedule.bin or events.jsonl must not be swallowed. The run keeps its
 * outcome and its eventHash, but it is reported not replayable and the worker result names the artifact error.
 */
class ArtifactWriteFailureRtTest {

    interface Body {
        void run(RewindScheduler sched) throws Throwable;
    }

    static final class FailingStream extends OutputStream {
        @Override
        public void write(int b) throws IOException {
            throw new IOException("No space left on device (injected)");
        }

        @Override
        public void write(byte[] b, int off, int len) throws IOException {
            throw new IOException("No space left on device (injected)");
        }
    }

    private static RewindScheduler.SessionResult runSession(Path runDir, Body body) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = 4L;
        cfg.maxSteps = 100_000L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            body.run(sched);
        } catch (Throwable t) {
            err = t;
        }
        return sched.endSession(err);
    }

    private static final Body COUNTER = sched -> {
        Object lock = new Object();
        int[] count = {0};
        RewindThread t1 = new RewindThread(() -> {
            RewindHooks.monitorEnter(lock, "Art.java", 10);
            try {
                RewindHooks.onFieldAccess("Art", "count", false, "Art.java", 11);
                int v = count[0];
                RewindHooks.onFieldAccess("Art", "count", true, "Art.java", 12);
                count[0] = v + 1;
            } finally {
                RewindHooks.monitorExit(lock, "Art.java", 13);
            }
        });
        t1.start();
        RewindHooks.monitorEnter(lock, "Art.java", 20);
        try {
            RewindHooks.onFieldAccess("Art", "count", false, "Art.java", 21);
            int v = count[0];
            RewindHooks.onFieldAccess("Art", "count", true, "Art.java", 22);
            count[0] = v + 1;
        } finally {
            RewindHooks.monitorExit(lock, "Art.java", 23);
        }
        RewindHooks.threadJoin(t1, "Art.java", 24);
        for (int i = 0; i < 3; i++) {
            RewindHooks.monitorEnter(lock, "Art.java", 30);
            RewindHooks.monitorExit(lock, "Art.java", 31);
        }
    };

    private static void inject(Object target, Class<?> cls, String name, Object value) throws Exception {
        Field f = cls.getDeclaredField(name);
        f.setAccessible(true);
        f.set(target, value);
    }

    private static Object read(Object target, Class<?> cls, String name) throws Exception {
        Field f = cls.getDeclaredField(name);
        f.setAccessible(true);
        return f.get(target);
    }

    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void scheduleWriteFailureMarksRunNotReplayableWithArtifactError(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionResult clean = runSession(dir.resolve("clean"), COUNTER);
        assertEquals("pass", clean.status);
        assertTrue(clean.replayable);
        assertNull(clean.artifactError);
        assertFalse(RewindScheduler.formatWorkerResultJson(clean).contains("artifactError"));

        RewindScheduler.SessionResult broken = runSession(dir.resolve("sched"), sched -> {
            Object writer = read(sched, RewindScheduler.class, "scheduleWriter");
            assertNotNull(writer, "a session with a runDir writes schedule.bin");
            inject(writer, ScheduleCodec.Writer.class, "out", new FailingStream());
            COUNTER.run(sched);
        });
        assertEquals("pass", broken.status, "the test outcome itself is still valid");
        assertEquals(clean.eventHash, broken.eventHash, "the execution is unchanged");
        assertFalse(broken.replayable, "a truncated schedule.bin must not be offered for replay");
        assertNotNull(broken.artifactError);
        assertTrue(broken.artifactError.contains("schedule.bin"), broken.artifactError);
        assertTrue(broken.artifactError.contains("injected"), broken.artifactError);
        String json = RewindScheduler.formatWorkerResultJson(broken);
        assertTrue(json.contains("\"replayable\":false"), json);
        assertTrue(json.contains("\"artifactError\":\""), json);
    }

    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void eventLogWriteFailureMarksRunNotReplayableAndKeepsHash(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionResult clean = runSession(dir.resolve("clean"), COUNTER);
        assertEquals("pass", clean.status);

        RewindScheduler.SessionResult broken = runSession(dir.resolve("events"), sched -> {
            Object log = read(sched, RewindScheduler.class, "eventLog");
            assertNotNull(log, "a session with a runDir keeps an event log");
            inject(log, EventLog.class, "out", new FailingStream());
            COUNTER.run(sched);
        });
        assertEquals("pass", broken.status);
        assertFalse(broken.replayable);
        assertNotNull(broken.artifactError);
        assertTrue(broken.artifactError.contains("events.jsonl"), broken.artifactError);
        assertTrue(broken.artifactError.contains("injected"), broken.artifactError);
        assertEquals(clean.eventHash, broken.eventHash, "eventHash still covers every event");
        assertEquals(clean.eventCount, broken.eventCount);
    }
}
