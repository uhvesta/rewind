package dev.rewind.rt;

import dev.rewind.agent.RewindClassTransformer;
import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import java.io.InputStream;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;

import static org.junit.jupiter.api.Assertions.*;

/**
 * VarHandle and atomic rewrites against a real javac-compiled target run through RewindClassTransformer
 * (A1:BC-06, BC-11, BC-12, BC-13):
 * <ul>
 *   <li>BC-06: no synthetic signature-polymorphic read before {@code set*}: exact handles work under staleReads;</li>
 *   <li>BC-11: stale-read locations are canonical: array elements never alias, distinct handles for one field share
 *   one history;</li>
 *   <li>BC-12: VarHandle release/acquire edges exist under detectRaces without a transform-time staleReads flag;</li>
 *   <li>BC-13: an injected spurious weak-CAS failure never hides the exception of an invalid access.</li>
 * </ul>
 */
class VarHandleMemoryLocationTest {
    private static final String TARGET = "dev.rewind.testtarget.VarHandleMemoryTarget";

    @TempDir Path dir;

    private interface Body {
        void run() throws Exception;
    }

    private static SessionResult runSession(SessionConfig cfg, Body body) throws Exception {
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            body.run();
        } catch (Throwable t) {
            err = t;
        }
        return sched.endSession(err);
    }

    private SessionConfig config(String name, long seed, boolean staleReads, boolean detectRaces) {
        SessionConfig cfg = new SessionConfig();
        cfg.runDir = dir.resolve(name);
        cfg.seed = seed;
        cfg.staleReads = staleReads;
        cfg.detectRaces = detectRaces;
        return cfg;
    }

    private static List<CanonicalEvent> eventsWithOp(Path runDir, String op) throws Exception {
        List<CanonicalEvent> out = new ArrayList<>();
        for (CanonicalEvent ev : EventLog.readAll(runDir.resolve("events.jsonl"))) {
            if (op.equals(ev.op)) {
                out.add(ev);
            }
        }
        return out;
    }

    private static Object call(Class<?> target, String method, Object... args) throws Exception {
        Class<?>[] types = new Class<?>[args.length];
        for (int i = 0; i < args.length; i++) {
            types[i] = args[i] instanceof Boolean ? boolean.class : args[i].getClass();
        }
        Method m = target.getMethod(method, types);
        try {
            return m.invoke(null, args);
        } catch (InvocationTargetException e) {
            Throwable cause = e.getCause();
            if (cause instanceof Exception) {
                throw (Exception) cause;
            }
            throw new AssertionError(cause);
        }
    }

    private static String message(SessionResult res) {
        return res.status + (res.failure != null ? ": " + res.failure.message : "");
    }

    @Test
    void exactVarHandleWritesWorkUnderStaleReads() throws Exception {
        // BC-06: before, set* on an exact handle threw WrongMethodTypeException ("()int but found ()Object").
        Class<?> target = loadTransformed(TARGET, true);
        String expected = "s=42 y=7/8 a=10,11 x=5";
        assertEquals(expected, call(target, "exactHandles"), "uninstrumented-equivalent result outside a session");
        for (long seed = 1; seed <= 3; seed++) {
            SessionConfig cfg = config("exact-" + seed, seed, true, false);
            Object[] out = new Object[1];
            SessionResult res = runSession(cfg, () -> out[0] = call(target, "exactHandles"));
            assertEquals("pass", res.status, () -> message(res));
            assertEquals(expected, out[0]);
        }
    }

    @Test
    void arrayElementHandlesNeverAliasAcrossIndices() throws Exception {
        // BC-11: arr[1] is never written, so no read of it may return a value (stale or not) other than 0.
        Class<?> target = loadTransformed(TARGET, true);
        for (long seed = 1; seed <= 12; seed++) {
            SessionConfig cfg = config("alias-" + seed, seed, true, false);
            Object[] out = new Object[1];
            SessionResult res = runSession(cfg, () -> out[0] = call(target, "arrayIndexAlias"));
            assertEquals("pass", res.status, () -> message(res));
            assertEquals(0, out[0], "seed " + seed + ": read of arr[1] returned a value only ever stored in arr[0]");
            for (CanonicalEvent ev : eventsWithOp(cfg.runDir, "chaos.stale_read")) {
                assertNotEquals("[1]", ev.res, "stale read of the never-written element (seed " + seed + ")");
            }
        }
    }

    @Test
    void sameArrayElementStillGetsStaleReads() throws Exception {
        // BC-11 positive side: canonical ids must not switch stale reads off for array elements.
        Class<?> target = loadTransformed(TARGET, true);
        int stale = 0;
        for (long seed = 1; seed <= 12; seed++) {
            SessionConfig cfg = config("same-" + seed, seed, true, false);
            Object[] out = new Object[1];
            SessionResult res = runSession(cfg, () -> out[0] = call(target, "arraySameIndex"));
            assertEquals("pass", res.status, () -> message(res));
            assertEquals(0, ((Integer) out[0]) & ~0x1FF, "only values 0..8 were ever stored");
            for (CanonicalEvent ev : eventsWithOp(cfg.runDir, "chaos.stale_read")) {
                assertEquals("[0]", ev.res);
                stale++;
            }
        }
        assertTrue(stale > 0, "concurrent same-element reads should observe a stale value for some seed");
    }

    @Test
    void distinctHandlesAndPlainAccessShareOneFieldHistory() throws Exception {
        // BC-11/BC-13 (audit "distinct handles for the same logical field create separate histories"): writes
        // through X and plain writes are visible as stale candidates to reads through the distinct handle X2.
        Class<?> target = loadTransformed(TARGET, true);
        int stale = 0;
        for (long seed = 1; seed <= 16; seed++) {
            SessionConfig cfg = config("fields-" + seed, seed, true, false);
            Object[] out = new Object[1];
            SessionResult res = runSession(cfg, () -> out[0] = call(target, "distinctHandlesSameField"));
            assertEquals("pass", res.status, () -> message(res));
            assertEquals(0, ((Integer) out[0]) & ~0x1F, "only values 0..4 were ever stored");
            for (CanonicalEvent ev : eventsWithOp(cfg.runDir, "chaos.stale_read")) {
                assertEquals("dev.rewind.testtarget.VarHandleMemoryTarget$Cell#x", ev.res);
                stale++;
            }
        }
        assertTrue(stale > 0, "reads through a second handle for the same field should see the shared history");
    }

    @Test
    void releaseAcquireVarHandlePublicationIsNotARaceUnderDetectRacesAlone() throws Exception {
        // BC-12: transformed WITHOUT -Drewind.staleReads; the VarHandle edge must still reach the race detector.
        Class<?> target = loadTransformed(TARGET, false);
        int observedRa = 0;
        int observedPlain = 0;
        for (long seed = 1; seed <= 6; seed++) {
            SessionConfig cfg = config("ra-" + seed, seed, false, true);
            Object[] out = new Object[1];
            SessionResult res = runSession(cfg, () -> out[0] = call(target, "flagPublication", true));
            assertEquals("pass", res.status, () -> message(res));
            boolean race = !eventsWithOp(cfg.runDir, "diag.data_race").isEmpty();
            if (Boolean.TRUE.equals(out[0])) {
                observedRa++;
                assertFalse(race, "setRelease/getAcquire publication reported as a race (seed " + seed + ")");
            }

            SessionConfig plain = config("plain-" + seed, seed, false, true);
            SessionResult res2 = runSession(plain, () -> out[0] = call(target, "flagPublication", false));
            assertEquals("pass", res2.status, () -> message(res2));
            if (Boolean.TRUE.equals(out[0])) {
                observedPlain++;
                assertFalse(eventsWithOp(plain.runDir, "diag.data_race").isEmpty(),
                        "plain set/get creates no edge: the data read is a race (seed " + seed + ")");
            }
        }
        assertTrue(observedRa > 0 && observedPlain > 0, "the consumer never observed the flag");
    }

    @Test
    void injectedWeakCasFailureNeverHidesAnException() throws Exception {
        // BC-13: before, ~25% of these calls returned false instead of throwing under staleReads.
        Class<?> target = loadTransformed(TARGET, true);
        String expected = call(target, "weakCasInvalid").toString();
        for (String part : expected.split(" ")) {
            assertTrue(part.contains("=40:") && part.endsWith("Exception"), "outside a session: " + expected);
        }
        int injected = 0;
        for (long seed = 1; seed <= 3; seed++) {
            SessionConfig cfg = config("weak-" + seed, seed, true, false);
            Object[] out = new Object[2];
            SessionResult res = runSession(cfg, () -> {
                out[0] = call(target, "weakCasInvalid");
                out[1] = call(target, "weakCasValidSpurious");
            });
            assertEquals("pass", res.status, () -> message(res));
            assertEquals(expected, out[0], "seed " + seed);
            int events = eventsWithOp(cfg.runDir, "chaos.spurious_weak_cas").size();
            // (hardware weak CAS may also fail spuriously, so failures >= injected events)
            assertTrue((Integer) out[1] >= events, "every injected failure is a failed attempt");
            injected += events;
        }
        assertTrue(injected > 0, "valid weak CAS calls must still get spurious failures injected");
    }

    // ---- helpers ----

    private static Class<?> loadTransformed(String className, boolean staleReadsAtTransform) throws Exception {
        String prev = System.getProperty("rewind.staleReads");
        RewindClassTransformer transformer;
        if (staleReadsAtTransform) {
            System.setProperty("rewind.staleReads", "true");
        } else {
            System.clearProperty("rewind.staleReads");
        }
        try {
            transformer = new RewindClassTransformer();
            ClassLoader parent = VarHandleMemoryLocationTest.class.getClassLoader();
            ClassLoader loader = new ClassLoader(parent) {
                @Override
                protected Class<?> loadClass(String name, boolean resolve) throws ClassNotFoundException {
                    if (name.startsWith(className)) {
                        Class<?> existing = findLoadedClass(name);
                        if (existing != null) {
                            return existing;
                        }
                        String internalName = name.replace('.', '/');
                        try (InputStream in = parent.getResourceAsStream(internalName + ".class")) {
                            if (in == null) {
                                throw new ClassNotFoundException(name);
                            }
                            byte[] raw = in.readAllBytes();
                            byte[] transformed = transformer.transform(null, parent, internalName, null, null, raw);
                            byte[] toDefine = transformed != null ? transformed : raw;
                            Class<?> defined = defineClass(name, toDefine, 0, toDefine.length);
                            if (resolve) {
                                resolveClass(defined);
                            }
                            return defined;
                        } catch (ClassNotFoundException e) {
                            throw e;
                        } catch (Exception e) {
                            throw new ClassNotFoundException(name, e);
                        }
                    }
                    return super.loadClass(name, resolve);
                }
            };
            // Initialize now: <clinit> registers the static handles while the property is set.
            return Class.forName(className, true, loader);
        } finally {
            if (prev == null) {
                System.clearProperty("rewind.staleReads");
            } else {
                System.setProperty("rewind.staleReads", prev);
            }
        }
    }
}
