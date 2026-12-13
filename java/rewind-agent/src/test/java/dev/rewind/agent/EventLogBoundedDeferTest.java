package dev.rewind.agent;

import dev.rewind.rt.EventLog;
import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.EventLog.EventKind;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.List;
import java.util.stream.Collectors;
import java.util.stream.Stream;

import static org.junit.jupiter.api.Assertions.*;

class EventLogBoundedDeferTest {

    private static final String PADDING =
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                    + "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    private static List<Path> listFiles(Path dir) throws IOException {
        if (!Files.exists(dir)) {
            return List.of();
        }
        try (Stream<Path> s = Files.list(dir)) {
            return s.collect(Collectors.toList());
        }
    }

    private static List<Path> listDeferTempFiles(Path dir) throws IOException {
        if (!Files.exists(dir)) {
            return List.of();
        }
        try (Stream<Path> s = Files.list(dir)) {
            return s.filter(p -> p.getFileName().toString().endsWith(".defer.tmp"))
                    .collect(Collectors.toList());
        }
    }

    private static void appendSampleEvent(EventLog log, long step, EventKind kind) throws IOException {
        log.append(
                step,
                step * 10L,
                "T-" + (step % 4L),
                kind,
                "STEP_OP",
                "com/example/Worker.java:" + (10 + (step % 90)),
                "ok",
                "payload-" + step + "-" + PADDING
        );
    }

    @Test
    void boundedDeferSpillsAndMatchesDirectBytesAndHashOnMaterialize(@TempDir Path dir) throws Exception {
        long budget = 32L * 1024L;
        Path directPath = dir.resolve("direct.jsonl");
        Path deferPath = dir.resolve("defer.jsonl");

        try (EventLog directLog = new EventLog(directPath, false);
             EventLog deferLog = new EventLog(deferPath, true, budget)) {

            for (long i = 0; i < 2000; i++) {
                EventKind kind = i == 0 ? EventKind.RUN_START : EventKind.STEP;
                appendSampleEvent(directLog, i, kind);
                appendSampleEvent(deferLog, i, kind);

                assertTrue(deferLog.getDeferredBytesInMemory() <= budget,
                        "Deferred in-memory bytes exceeded budget: " + deferLog.getDeferredBytesInMemory());
                if (deferLog.isDeferredSpilled()) {
                    assertEquals(0L, deferLog.getDeferredBytesInMemory());
                    assertFalse(Files.exists(deferPath));
                    assertEquals(1, listDeferTempFiles(dir).size());
                }
            }

            assertTrue(deferLog.isDeferredSpilled());
            assertEquals(0L, deferLog.getDeferredBytesInMemory());
            assertFalse(Files.exists(deferPath));
            assertEquals(1, listDeferTempFiles(dir).size());

            deferLog.materializeIfDeferred();

            assertFalse(deferLog.isDeferredSpilled());
            assertEquals(0L, deferLog.getDeferredBytesInMemory());
            assertTrue(Files.exists(deferPath));
            assertEquals(0, listDeferTempFiles(dir).size());

            for (long i = 2000; i < 2025; i++) {
                EventKind kind = i == 2024 ? EventKind.RUN_END : EventKind.STEP;
                appendSampleEvent(directLog, i, kind);
                appendSampleEvent(deferLog, i, kind);
            }

            assertFalse(deferLog.isDeferredSpilled());
            assertTrue(Files.exists(deferPath));
            assertEquals(0, listDeferTempFiles(dir).size());

            directLog.close();
            deferLog.close();

            assertArrayEquals(Files.readAllBytes(directPath), Files.readAllBytes(deferPath));
            assertEquals(directLog.getEventHash(), deferLog.getEventHash());
            assertEquals(directLog.getEventCount(), deferLog.getEventCount());
            assertEquals(2025L, deferLog.getEventCount());
        }
    }

    @Test
    void boundedDeferDeletesSpillFileOnDiscardClose(@TempDir Path dir) throws Exception {
        Path directDir = dir.resolve("direct");
        Path passDir = dir.resolve("pass");
        Path directPath = directDir.resolve("direct.jsonl");
        Path passPath = passDir.resolve("pass.jsonl");

        String expectedHash;
        long expectedCount;
        try (EventLog directLog = new EventLog(directPath, false)) {
            EventLog passLog = new EventLog(passPath, true, 16L * 1024L);
            for (long i = 0; i < 1200; i++) {
                EventKind kind = i == 0 ? EventKind.RUN_START : EventKind.STEP;
                appendSampleEvent(directLog, i, kind);
                appendSampleEvent(passLog, i, kind);
                assertTrue(passLog.getDeferredBytesInMemory() <= 16L * 1024L);
            }

            assertTrue(passLog.isDeferredSpilled());
            assertEquals(0L, passLog.getDeferredBytesInMemory());
            assertFalse(Files.exists(passPath));
            assertEquals(1, listDeferTempFiles(passDir).size());

            String passHash = passLog.getEventHash();
            long passCount = passLog.getEventCount();
            expectedHash = directLog.getEventHash();
            expectedCount = directLog.getEventCount();

            assertEquals(expectedHash, passHash);
            assertEquals(expectedCount, passCount);

            passLog.close();

            assertFalse(Files.exists(passPath));
            assertEquals(0, listDeferTempFiles(passDir).size());
            assertEquals(0, listFiles(passDir).size());
        }
    }

    @Test
    void smallDeferredLogStaysInMemoryWithoutSpilling(@TempDir Path dir) throws Exception {
        Path logPath = dir.resolve("small.jsonl");
        try (EventLog log = new EventLog(logPath, true, EventLog.DEFAULT_MAX_DEFERRED_BYTES)) {
            for (long i = 0; i < 50; i++) {
                log.append(i, i * 5L, "T-1", EventKind.STEP, "OP", "Loc.java:1", "ok", "small-" + i);
            }

            assertFalse(log.isDeferredSpilled());
            assertTrue(log.getDeferredBytesInMemory() > 0L);
            assertEquals(0, listFiles(dir).size());

            log.materializeIfDeferred();
            assertFalse(log.isDeferredSpilled());
            assertEquals(0L, log.getDeferredBytesInMemory());
            assertTrue(Files.exists(logPath));

            log.close();
        }

        List<CanonicalEvent> events = EventLog.readAll(logPath);
        assertEquals(50, events.size());
        assertEquals(0L, events.get(0).step);
        assertEquals("small-49", events.get(49).detail);
    }

    @Test
    void zeroBudgetSpillsOnFirstAppendAndRejectsNegativeBudget(@TempDir Path dir) throws Exception {
        assertThrows(IllegalArgumentException.class,
                () -> new EventLog(dir.resolve("bad.jsonl"), true, -1L));

        Path directPath = dir.resolve("direct").resolve("direct.jsonl");
        Path deferPath = dir.resolve("defer").resolve("defer.jsonl");

        try (EventLog directLog = new EventLog(directPath, false);
             EventLog deferLog = new EventLog(deferPath, true, 0L)) {

            for (long i = 0; i < 10; i++) {
                appendSampleEvent(directLog, i, i == 0 ? EventKind.RUN_START : EventKind.STEP);
                appendSampleEvent(deferLog, i, i == 0 ? EventKind.RUN_START : EventKind.STEP);
                assertTrue(deferLog.isDeferredSpilled());
                assertEquals(0L, deferLog.getDeferredBytesInMemory());
            }

            assertFalse(Files.exists(deferPath));
            assertEquals(1, listDeferTempFiles(deferPath.getParent()).size());

            deferLog.materializeIfDeferred();
            assertFalse(deferLog.isDeferredSpilled());
            assertTrue(Files.exists(deferPath));
            assertEquals(0, listDeferTempFiles(deferPath.getParent()).size());

            for (long i = 10; i < 15; i++) {
                appendSampleEvent(directLog, i, i == 14 ? EventKind.RUN_END : EventKind.STEP);
                appendSampleEvent(deferLog, i, i == 14 ? EventKind.RUN_END : EventKind.STEP);
            }

            directLog.close();
            deferLog.close();

            assertArrayEquals(Files.readAllBytes(directPath), Files.readAllBytes(deferPath));
            assertEquals(directLog.getEventHash(), deferLog.getEventHash());
            assertEquals(directLog.getEventCount(), deferLog.getEventCount());
            assertEquals(15L, deferLog.getEventCount());
            assertEquals(0, listDeferTempFiles(deferPath.getParent()).size());
        }
    }
}
