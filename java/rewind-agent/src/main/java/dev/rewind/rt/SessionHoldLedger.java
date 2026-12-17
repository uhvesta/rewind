package dev.rewind.rt;

import java.util.Iterator;
import java.util.LinkedHashMap;
import java.util.Map;

/**
 * Tracks per-acquisition resource holds by primitive {@code (tid, sessionEpoch)} keys
 * so completed {@link Thread} instances are never retained and cross-thread releases
 * retire the acquiring thread's held-resource metadata cleanly.
 */
final class SessionHoldLedger {
    private static final class HoldKey {
        final int tid;
        final long sessionEpoch;

        HoldKey(int tid, long sessionEpoch) {
            this.tid = tid;
            this.sessionEpoch = sessionEpoch;
        }

        @Override
        public boolean equals(Object o) {
            if (this == o) return true;
            if (!(o instanceof HoldKey)) return false;
            HoldKey other = (HoldKey) o;
            return tid == other.tid && sessionEpoch == other.sessionEpoch;
        }

        @Override
        public int hashCode() {
            return 31 * tid + Long.hashCode(sessionEpoch);
        }
    }

    private final String resourcePrefix;
    private final Map<HoldKey, Integer> holds = new LinkedHashMap<>();

    SessionHoldLedger(String resourcePrefix) {
        this.resourcePrefix = resourcePrefix;
    }

    private void pruneOtherSessions(long currentEpoch) {
        if (holds.isEmpty()) {
            return;
        }
        if (currentEpoch == 0L) {
            holds.clear();
            return;
        }
        Iterator<HoldKey> it = holds.keySet().iterator();
        while (it.hasNext()) {
            if (it.next().sessionEpoch != currentEpoch) {
                it.remove();
            }
        }
    }

    void acquire(int count) {
        if (count <= 0) {
            return;
        }
        long epoch = RewindScheduler.currentSessionEpoch();
        int tid = RewindScheduler.currentThreadId();
        pruneOtherSessions(epoch);
        if (epoch == 0L || tid < 0) {
            return;
        }
        HoldKey key = new HoldKey(tid, epoch);
        Integer prev = holds.get(key);
        int held = prev != null ? prev.intValue() : 0;
        holds.put(key, held + count);
        if (held == 0) {
            RewindScheduler.recordHeldResourceAcquired(resourcePrefix + tid);
        }
    }

    void release(int count) {
        if (count <= 0 || holds.isEmpty()) {
            return;
        }
        long epoch = RewindScheduler.currentSessionEpoch();
        pruneOtherSessions(epoch);
        if (holds.isEmpty()) {
            return;
        }
        int remaining = count;
        int tid = RewindScheduler.currentThreadId();
        if (tid >= 0) {
            HoldKey selfKey = new HoldKey(tid, epoch);
            Integer selfHeld = holds.get(selfKey);
            if (selfHeld != null) {
                int held = selfHeld.intValue();
                if (held > remaining) {
                    holds.put(selfKey, held - remaining);
                    return;
                }
                holds.remove(selfKey);
                RewindScheduler.recordHeldResourceReleased(selfKey.tid, selfKey.sessionEpoch, resourcePrefix + selfKey.tid);
                remaining -= held;
            }
        }
        if (remaining > 0 && !holds.isEmpty()) {
            Iterator<Map.Entry<HoldKey, Integer>> it = holds.entrySet().iterator();
            while (remaining > 0 && it.hasNext()) {
                Map.Entry<HoldKey, Integer> entry = it.next();
                HoldKey key = entry.getKey();
                int held = entry.getValue().intValue();
                if (held <= remaining) {
                    remaining -= held;
                    it.remove();
                    RewindScheduler.recordHeldResourceReleased(key.tid, key.sessionEpoch, resourcePrefix + key.tid);
                } else {
                    entry.setValue(held - remaining);
                    remaining = 0;
                }
            }
        }
    }

    int trackedHolderCount() {
        return holds.size();
    }
}
