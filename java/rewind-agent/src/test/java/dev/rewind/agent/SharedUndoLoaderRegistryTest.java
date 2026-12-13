package dev.rewind.agent;

import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.junit.jupiter.api.Test;

/**
 * F-RTSOUND-06 / A1:WW-04: the warm runner cleared the static-mutation registry after every run, although a reused
 * shared undo loader never re-transforms (and so never re-registers) the classes it already defined. The decision
 * is a pure function so it can be checked without starting a warm RPC session; executeWarmRun itself needs the
 * worker protocol and is covered end to end.
 */
class SharedUndoLoaderRegistryTest {

    @Test
    void registryIsKeptWhileTheSharedUndoLoaderIsReused() {
        assertFalse(RewindRunner.shouldClearStaticMutationRegistry(true, true),
                "a live shared loader's classes will not be registered again; keep their registrations");
    }

    @Test
    void registryIsClearedWhenNoLoaderIsReused() {
        assertTrue(RewindRunner.shouldClearStaticMutationRegistry(false, false), "fresh loader per run");
        assertTrue(RewindRunner.shouldClearStaticMutationRegistry(false, true), "undo log off: shared loader unused");
        assertTrue(RewindRunner.shouldClearStaticMutationRegistry(true, false), "shared loader retired after this run");
    }
}
