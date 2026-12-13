package dev.rewind.rt;

import java.lang.reflect.Field;
import java.lang.reflect.Modifier;
import java.util.Arrays;
import java.util.Collections;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;

/**
 * Epoch-stamped write barrier for PUTSTATIC on user classes.
 * Records only the first write to each static field per epoch and rolls back
 * dirtied fields in sub-25-microsecond time between warm-daemon runs.
 * Zero external dependencies (java.base only).
 */
public final class RewindStaticUndoLog {

    public static volatile boolean ACTIVE = false;
    private static volatile int currentEpoch = 0;

    private static final Object LOG_LOCK = new Object();
    private static final ConcurrentHashMap<String, Integer> SLOT_BY_KEY = new ConcurrentHashMap<>();
    private static final Set<String> UNSAFE_CLASSES =
            Collections.newSetFromMap(new ConcurrentHashMap<String, Boolean>());

    private static volatile SlotEntry[] slots = new SlotEntry[256];
    private static int slotCount = 0;

    private static SlotEntry[] dirtySlots = new SlotEntry[128];
    private static int dirtyCount = 0;

    private static boolean epochRollbackFailed = false;
    private static volatile boolean lastRollbackClean = true;
    private static volatile long lastRollbackNanos = 0L;
    private static volatile boolean hasUnsafeClassFlag = false;

    static final class SlotEntry {
        final int slotId;
        final String ownerInternalName;
        final String fieldName;
        final String descriptor;
        final char kind;

        volatile Field cachedField;
        volatile Class<?> cachedOwnerClass;
        int recordedEpoch = -1;

        boolean origZ;
        byte origB;
        char origC;
        short origS;
        int origI;
        long origJ;
        float origF;
        double origD;
        Object origL;

        SlotEntry(int slotId, String ownerInternalName, String fieldName, String descriptor) {
            this.slotId = slotId;
            this.ownerInternalName = ownerInternalName;
            this.fieldName = fieldName;
            this.descriptor = descriptor;
            this.kind = parseKind(descriptor);
        }

        private static char parseKind(String desc) {
            if (desc == null || desc.isEmpty()) {
                return 'L';
            }
            char c = desc.charAt(0);
            switch (c) {
                case 'Z':
                case 'B':
                case 'C':
                case 'S':
                case 'I':
                case 'J':
                case 'F':
                case 'D':
                    return c;
                default:
                    return 'L';
            }
        }
    }

    private RewindStaticUndoLog() {
    }

    private static String normalizeOwner(String ownerInternalName) {
        if (ownerInternalName == null) {
            return "";
        }
        return ownerInternalName.replace('.', '/');
    }

    public static int registerStaticField(String ownerInternalName, String fieldName, String descriptor) {
        String normOwner = normalizeOwner(ownerInternalName);
        String safeName = fieldName != null ? fieldName : "";
        String safeDesc = (descriptor != null && !descriptor.isEmpty()) ? descriptor : "Ljava/lang/Object;";
        String key = normOwner + "#" + safeName;
        Integer existing = SLOT_BY_KEY.get(key);
        if (existing != null) {
            return existing.intValue();
        }
        synchronized (LOG_LOCK) {
            existing = SLOT_BY_KEY.get(key);
            if (existing != null) {
                return existing.intValue();
            }
            int id = slotCount++;
            SlotEntry entry = new SlotEntry(id, normOwner, safeName, safeDesc);
            SlotEntry[] arr = slots;
            if (id >= arr.length) {
                SlotEntry[] grown = Arrays.copyOf(arr, arr.length * 2);
                grown[id] = entry;
                slots = grown;
            } else {
                arr[id] = entry;
            }
            SLOT_BY_KEY.put(key, Integer.valueOf(id));
            return id;
        }
    }

    public static void onBeforePutStatic(Class<?> ownerClass, int slotId) {
        if (!ACTIVE || slotId < 0) {
            return;
        }
        SlotEntry[] arr = slots;
        if (slotId >= arr.length) {
            return;
        }
        SlotEntry entry = arr[slotId];
        if (entry == null) {
            return;
        }
        int ep = currentEpoch;
        if (entry.recordedEpoch == ep) {
            return;
        }
        recordFirstWriteLocked(entry, ownerClass, ep);
    }

    private static void recordFirstWriteLocked(SlotEntry entry, Class<?> ownerClass, int ep) {
        synchronized (LOG_LOCK) {
            if (!ACTIVE || entry.recordedEpoch == ep) {
                return;
            }
            try {
                Field f = entry.cachedField;
                if (f == null) {
                    f = resolveField(ownerClass, entry);
                    if (f == null) {
                        epochRollbackFailed = true;
                        return;
                    }
                    entry.cachedField = f;
                    entry.cachedOwnerClass = ownerClass != null ? ownerClass : f.getDeclaringClass();
                }
                if (Modifier.isFinal(f.getModifiers())) {
                    epochRollbackFailed = true;
                    return;
                }
                switch (entry.kind) {
                    case 'Z':
                        entry.origZ = f.getBoolean(null);
                        break;
                    case 'B':
                        entry.origB = f.getByte(null);
                        break;
                    case 'C':
                        entry.origC = f.getChar(null);
                        break;
                    case 'S':
                        entry.origS = f.getShort(null);
                        break;
                    case 'I':
                        entry.origI = f.getInt(null);
                        break;
                    case 'J':
                        entry.origJ = f.getLong(null);
                        break;
                    case 'F':
                        entry.origF = f.getFloat(null);
                        break;
                    case 'D':
                        entry.origD = f.getDouble(null);
                        break;
                    default:
                        entry.origL = f.get(null);
                        break;
                }
                entry.recordedEpoch = ep;
                if (dirtyCount >= dirtySlots.length) {
                    dirtySlots = Arrays.copyOf(dirtySlots, dirtySlots.length * 2);
                }
                dirtySlots[dirtyCount++] = entry;
            } catch (Throwable ignored) {
                epochRollbackFailed = true;
            }
        }
    }

    private static Field resolveField(Class<?> ownerClass, SlotEntry entry) {
        Class<?> cls = ownerClass;
        if (cls == null && entry.ownerInternalName != null && !entry.ownerInternalName.isEmpty()) {
            try {
                cls = RewindCompat.loadReflectiveClass(
                        entry.ownerInternalName.replace('/', '.'),
                        Thread.currentThread().getContextClassLoader());
            } catch (ClassNotFoundException ignored) {
                return null;
            }
        }
        Field found = findStaticFieldInHierarchy(cls, entry.fieldName);
        if (found != null) {
            found.setAccessible(true);
        }
        return found;
    }

    private static Field findStaticFieldInHierarchy(Class<?> cls, String fieldName) {
        Class<?> cur = cls;
        while (cur != null) {
            try {
                Field f = cur.getDeclaredField(fieldName);
                if (Modifier.isStatic(f.getModifiers())) {
                    return f;
                }
            } catch (NoSuchFieldException ignored) {
            }
            for (Class<?> iface : cur.getInterfaces()) {
                Field f = findStaticFieldInHierarchy(iface, fieldName);
                if (f != null) {
                    return f;
                }
            }
            cur = cur.getSuperclass();
        }
        return null;
    }

    public static void markUnsafeClass(String ownerInternalName) {
        if (ownerInternalName != null && !ownerInternalName.isEmpty()) {
            UNSAFE_CLASSES.add(normalizeOwner(ownerInternalName));
        }
        hasUnsafeClassFlag = true;
    }

    public static boolean hasUnsafeClass() {
        return hasUnsafeClassFlag;
    }

    public static void beginEpoch() {
        synchronized (LOG_LOCK) {
            int next = currentEpoch + 1;
            if (next <= 0) {
                next = 1;
                SlotEntry[] arr = slots;
                int count = slotCount;
                for (int i = 0; i < count; i++) {
                    SlotEntry entry = arr[i];
                    if (entry != null) {
                        entry.recordedEpoch = -1;
                    }
                }
            }
            currentEpoch = next;
            for (int i = 0; i < dirtyCount; i++) {
                SlotEntry entry = dirtySlots[i];
                if (entry != null) {
                    entry.origL = null;
                }
                dirtySlots[i] = null;
            }
            dirtyCount = 0;
            epochRollbackFailed = false;
            lastRollbackClean = true;
            ACTIVE = true;
        }
    }

    public static boolean rollbackEpoch() {
        synchronized (LOG_LOCK) {
            ACTIVE = false;
            long startNs = System.nanoTime();
            boolean clean = !epochRollbackFailed;
            for (int i = 0; i < dirtyCount; i++) {
                SlotEntry entry = dirtySlots[i];
                dirtySlots[i] = null;
                if (entry == null) {
                    continue;
                }
                try {
                    Field f = entry.cachedField;
                    if (f == null) {
                        clean = false;
                        continue;
                    }
                    switch (entry.kind) {
                        case 'Z':
                            f.setBoolean(null, entry.origZ);
                            break;
                        case 'B':
                            f.setByte(null, entry.origB);
                            break;
                        case 'C':
                            f.setChar(null, entry.origC);
                            break;
                        case 'S':
                            f.setShort(null, entry.origS);
                            break;
                        case 'I':
                            f.setInt(null, entry.origI);
                            break;
                        case 'J':
                            f.setLong(null, entry.origJ);
                            break;
                        case 'F':
                            f.setFloat(null, entry.origF);
                            break;
                        case 'D':
                            f.setDouble(null, entry.origD);
                            break;
                        default:
                            f.set(null, entry.origL);
                            break;
                    }
                } catch (Throwable ignored) {
                    clean = false;
                } finally {
                    entry.origL = null;
                }
            }
            dirtyCount = 0;
            lastRollbackNanos = System.nanoTime() - startNs;
            lastRollbackClean = clean;
            return clean && !hasUnsafeClassFlag;
        }
    }

    public static int getDirtyCount() {
        synchronized (LOG_LOCK) {
            return dirtyCount;
        }
    }

    public static long getLastRollbackNanos() {
        return lastRollbackNanos;
    }

    public static boolean isLastRollbackClean() {
        return lastRollbackClean;
    }

    public static int getCurrentEpoch() {
        return currentEpoch;
    }

    public static void resetForTest() {
        synchronized (LOG_LOCK) {
            ACTIVE = false;
            currentEpoch = 0;
            slotCount = 0;
            dirtyCount = 0;
            epochRollbackFailed = false;
            lastRollbackClean = true;
            lastRollbackNanos = 0L;
            hasUnsafeClassFlag = false;
            slots = new SlotEntry[256];
            dirtySlots = new SlotEntry[128];
            SLOT_BY_KEY.clear();
            UNSAFE_CLASSES.clear();
        }
    }
}
