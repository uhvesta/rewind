package dev.rewind.agent;

import dev.rewind.rt.RewindProcessSupport;

/**
 * Parent-process watch for the worker guard (A1:MR-04). Reports death only after {@link #REQUIRED_DEAD_POLLS}
 * consecutive polls in which the OS positively said the parent is gone. A failed or unsupported inspection
 * ({@link RewindProcessSupport#UNKNOWN}) never counts toward death and never resets it to alive either; the
 * stdin sentinel and the CLI's own kill remain the backstops when liveness cannot be inspected.
 */
final class ParentDeathDetector {

    /** Consecutive confirmed-dead polls required before the guard halts the worker. */
    static final int REQUIRED_DEAD_POLLS = 3;

    interface Inspector {
        /** One of {@link RewindProcessSupport#ALIVE}, {@link RewindProcessSupport#DEAD}, {@link RewindProcessSupport#UNKNOWN}. */
        int liveness(long pid);
    }

    static final Inspector SYSTEM = new Inspector() {
        @Override
        public int liveness(long pid) {
            return RewindProcessSupport.processLiveness(pid);
        }
    };

    private final long parentPid;
    private final Inspector inspector;
    private int consecutiveDead = 0;

    ParentDeathDetector(long parentPid, Inspector inspector) {
        this.parentPid = parentPid;
        this.inspector = inspector;
    }

    /** One poll; true once the parent's death has been confirmed on enough consecutive polls. */
    boolean pollConfirmsDeath() {
        if (parentPid <= 0L) {
            return false;
        }
        int state;
        try {
            state = inspector.liveness(parentPid);
        } catch (Throwable t) {
            state = RewindProcessSupport.UNKNOWN;
        }
        if (state == RewindProcessSupport.DEAD) {
            consecutiveDead++;
        } else if (state == RewindProcessSupport.ALIVE) {
            consecutiveDead = 0;
        }
        return consecutiveDead >= REQUIRED_DEAD_POLLS;
    }
}
