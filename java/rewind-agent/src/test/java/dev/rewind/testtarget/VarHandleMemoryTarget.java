package dev.rewind.testtarget;

import java.lang.invoke.MethodHandles;
import java.lang.invoke.VarHandle;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicIntegerArray;
import java.util.concurrent.atomic.AtomicReferenceFieldUpdater;

/**
 * Real javac-compiled VarHandle / atomic target instrumented by RewindClassTransformer in
 * VarHandleMemoryLocationTest (A1:BC-06, BC-11, BC-12, BC-13).
 */
public final class VarHandleMemoryTarget {
    private VarHandleMemoryTarget() {}

    public static final class Cell {
        public int x;
        public int data;
        public boolean flag;
        public final int fixed = 7;
        public volatile String s;
        public long y;
    }

    static int sx;

    static final VarHandle X;
    static final VarHandle X2;
    static final VarHandle FLAG;
    static final VarHandle FIXED;
    static final VarHandle ARR;
    static final AtomicReferenceFieldUpdater<Cell, String> S =
            AtomicReferenceFieldUpdater.newUpdater(Cell.class, String.class, "s");

    static {
        try {
            MethodHandles.Lookup l = MethodHandles.lookup();
            X = l.findVarHandle(Cell.class, "x", int.class);
            X2 = l.findVarHandle(Cell.class, "x", int.class);
            FLAG = l.findVarHandle(Cell.class, "flag", boolean.class);
            FIXED = l.findVarHandle(Cell.class, "fixed", int.class);
            ARR = MethodHandles.arrayElementVarHandle(int[].class);
        } catch (ReflectiveOperationException e) {
            throw new ExceptionInInitializerError(e);
        }
    }

    /**
     * BC-06: exact handles (static, instance, array, and an unreflected one) written through set / setVolatile /
     * getAndAdd. Returns a summary; any WrongMethodTypeException escapes.
     */
    public static String exactHandles() throws Exception {
        MethodHandles.Lookup l = MethodHandles.lookup();
        VarHandle sv = l.findStaticVarHandle(VarHandleMemoryTarget.class, "sx", int.class).withInvokeExactBehavior();
        sv.set(42);
        int s = (int) sv.get();
        Cell c = new Cell();
        VarHandle yv = l.findVarHandle(Cell.class, "y", long.class).withInvokeExactBehavior();
        yv.setVolatile(c, 7L);
        long y = (long) yv.getAndAdd(c, 1L);
        VarHandle av = MethodHandles.arrayElementVarHandle(int[].class).withInvokeExactBehavior();
        int[] a = new int[2];
        av.set(a, 0, 10);
        av.set(a, 1, 11);
        VarHandle uv = l.unreflectVarHandle(Cell.class.getField("x")).withInvokeExactBehavior();
        uv.set(c, 5);
        return "s=" + s + " y=" + y + "/" + c.y + " a=" + a[0] + "," + a[1] + " x=" + c.x;
    }

    /** BC-11: the writer only writes arr[0], the reader only reads arr[1]. Returns any non-zero value read. */
    public static int arrayIndexAlias() throws Exception {
        int[] arr = new int[2];
        int[] bad = new int[1];
        Thread w = new Thread(() -> {
            for (int i = 1; i <= 40; i++) {
                ARR.set(arr, 0, i);
            }
        });
        Thread r = new Thread(() -> {
            for (int i = 0; i < 40; i++) {
                int v = (int) ARR.get(arr, 1);
                if (v != 0) {
                    bad[0] = v;
                }
            }
        });
        w.start();
        r.start();
        w.join();
        r.join();
        return bad[0];
    }

    /** BC-11 positive side: same element written and read concurrently. Returns the values read (bitmask). */
    public static int arraySameIndex() throws Exception {
        int[] arr = new int[1];
        int[] seen = new int[1];
        Thread w = new Thread(() -> {
            for (int i = 1; i <= 8; i++) {
                ARR.set(arr, 0, i);
            }
        });
        Thread r = new Thread(() -> {
            for (int i = 0; i < 8; i++) {
                seen[0] |= 1 << (int) ARR.get(arr, 0);
            }
        });
        w.start();
        r.start();
        w.join();
        r.join();
        return seen[0];
    }

    /**
     * BC-11 canonical ids: one thread writes {@code Cell.x} through handle X and plainly, another reads it through
     * a distinct handle X2. Returns the values read (bitmask over 0..4).
     */
    public static int distinctHandlesSameField() throws Exception {
        Cell c = new Cell();
        int[] seen = new int[1];
        Thread w = new Thread(() -> {
            X.set(c, 1);
            X.set(c, 2);
            c.x = 3;
            X.set(c, 4);
        });
        Thread r = new Thread(() -> {
            for (int i = 0; i < 6; i++) {
                seen[0] |= 1 << (int) X2.get(c);
            }
        });
        w.start();
        r.start();
        w.join();
        r.join();
        return seen[0];
    }

    /**
     * BC-12: the producer writes plain data, then publishes {@code flag} through setRelease (or plain set); the
     * consumer reads the flag through getAcquire (or plain get) and then the data. Returns what it observed.
     */
    public static boolean flagPublication(boolean releaseAcquire) throws Exception {
        Cell c = new Cell();
        Thread p = new Thread(() -> {
            c.data = 42;
            if (releaseAcquire) {
                FLAG.setRelease(c, true);
            } else {
                FLAG.set(c, true);
            }
        });
        p.start();
        Thread.sleep(50L);
        boolean observed = releaseAcquire ? (boolean) FLAG.getAcquire(c) : (boolean) FLAG.get(c);
        int d = c.data;
        p.join();
        if (observed && releaseAcquire && d != 42) {
            throw new AssertionError("published data not visible");
        }
        return observed;
    }

    interface Op {
        void run() throws Throwable;
    }

    private static String throwsCount(Op op, int times) {
        int thrown = 0;
        String type = "-";
        for (int i = 0; i < times; i++) {
            try {
                op.run();
            } catch (Throwable t) {
                thrown++;
                type = t.getClass().getSimpleName();
            }
        }
        return thrown + ":" + type;
    }

    /** BC-13: invalid weak CAS calls must throw every time, injected spurious failure or not. */
    @SuppressWarnings({"deprecation", "unchecked", "rawtypes"})
    public static String weakCasInvalid() {
        Cell nullCell = null;
        Cell c = new Cell();
        AtomicInteger nullAtomic = null;
        AtomicIntegerArray small = new AtomicIntegerArray(1);
        AtomicReferenceFieldUpdater raw = S;
        StringBuilder sb = new StringBuilder();
        sb.append("vhNull=").append(throwsCount(() -> X.weakCompareAndSet(nullCell, 0, 1), 40));
        sb.append(" vhOob=").append(throwsCount(() -> ARR.weakCompareAndSetPlain(new int[1], 5, 0, 1), 40));
        sb.append(" vhReadOnly=").append(throwsCount(() -> FIXED.weakCompareAndSet(c, 7, 8), 40));
        sb.append(" atomicNull=").append(throwsCount(() -> nullAtomic.weakCompareAndSet(0, 1), 40));
        sb.append(" atomicOob=").append(throwsCount(() -> small.weakCompareAndSet(3, 0, 1), 40));
        sb.append(" updaterType=").append(throwsCount(() -> raw.weakCompareAndSet(c, null, Integer.valueOf(5)), 40));
        return sb.toString();
    }

    /** BC-13 positive side: valid weak CAS loops; returns how many attempts failed spuriously. */
    public static int weakCasValidSpurious() {
        Cell c = new Cell();
        int[] arr = new int[1];
        AtomicInteger ai = new AtomicInteger();
        int spurious = 0;
        for (int i = 0; i < 30; i++) {
            while (!X.weakCompareAndSet(c, i, i + 1)) {
                spurious++;
            }
            while (!ARR.weakCompareAndSetPlain(arr, 0, i, i + 1)) {
                spurious++;
            }
            while (!ai.weakCompareAndSetVolatile(i, i + 1)) {
                spurious++;
            }
        }
        if (c.x != 30 || arr[0] != 30 || ai.get() != 30) {
            throw new AssertionError("weak CAS lost an update");
        }
        return spurious;
    }
}
