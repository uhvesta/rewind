// semdiff-min-jdk: 9
// semdiff-modes: inactive,active,active-stale,active-race
// A1:BC-13: under staleReads a weak CAS could be replaced by an injected spurious failure without running the real
// access, so a null receiver, an out-of-bounds index, an unsupported access mode or a wrongly typed value returned
// false instead of throwing. Each invalid call below runs 40 times and must throw every time. Valid weak CAS loops
// must still complete with the right final values (a spurious failure is legal there and not printed).
import java.lang.invoke.MethodHandles;
import java.lang.invoke.VarHandle;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicIntegerArray;
import java.util.concurrent.atomic.AtomicReferenceFieldUpdater;

public class WeakCasInvalidAccess {
    int x;
    final int fixed = 7;
    volatile String s;

    static final VarHandle X;
    static final VarHandle FIXED;
    static final VarHandle ARR = MethodHandles.arrayElementVarHandle(int[].class);
    static final VarHandle SARR = MethodHandles.arrayElementVarHandle(String[].class);
    static final AtomicReferenceFieldUpdater<WeakCasInvalidAccess, String> S =
            AtomicReferenceFieldUpdater.newUpdater(WeakCasInvalidAccess.class, String.class, "s");

    static {
        try {
            X = MethodHandles.lookup().findVarHandle(WeakCasInvalidAccess.class, "x", int.class);
            FIXED = MethodHandles.lookup().findVarHandle(WeakCasInvalidAccess.class, "fixed", int.class);
        } catch (ReflectiveOperationException e) {
            throw new ExceptionInInitializerError(e);
        }
    }

    interface Op {
        void run() throws Throwable;
    }

    static void probe(String label, Op op) {
        int thrown = 0;
        String type = "-";
        for (int i = 0; i < 40; i++) {
            try {
                op.run();
            } catch (Throwable t) {
                thrown++;
                type = t.getClass().getName();
            }
        }
        System.out.println("SEMDIFF " + label + " thrown=" + thrown + " " + type);
    }

    @SuppressWarnings({"deprecation", "unchecked", "rawtypes"})
    public static void main(String[] args) {
        final WeakCasInvalidAccess nul = null;
        final WeakCasInvalidAccess o = new WeakCasInvalidAccess();
        final AtomicInteger nullAtomic = null;
        final AtomicIntegerArray small = new AtomicIntegerArray(1);
        final AtomicReferenceFieldUpdater raw = S;
        final Object[] notStrings = new Object[] {Integer.valueOf(1)};
        probe("vh.nullReceiver", () -> X.weakCompareAndSet(nul, 0, 1));
        probe("vh.nullReceiverPlain", () -> X.weakCompareAndSetPlain(nul, 0, 1));
        probe("vh.indexOutOfBounds", () -> ARR.weakCompareAndSetPlain(new int[1], 5, 0, 1));
        probe("vh.negativeIndex", () -> ARR.weakCompareAndSetAcquire(new int[1], -1, 0, 1));
        probe("vh.nullArray", () -> ARR.weakCompareAndSetRelease((int[]) null, 0, 0, 1));
        probe("vh.readOnlyField", () -> FIXED.weakCompareAndSet(o, 7, 8));
        probe("vh.wrongValueType", () -> SARR.weakCompareAndSet((Object[]) new String[1], 0, (Object) null, notStrings[0]));
        probe("atomic.nullReceiver", () -> nullAtomic.weakCompareAndSet(0, 1));
        probe("atomic.indexOutOfBounds", () -> small.weakCompareAndSet(3, 0, 1));
        probe("updater.nullTarget", () -> raw.weakCompareAndSet(null, null, "x"));
        probe("updater.wrongValueType", () -> raw.weakCompareAndSet(o, null, Integer.valueOf(5)));
        int[] arr = new int[1];
        AtomicInteger ai = new AtomicInteger();
        for (int i = 0; i < 50; i++) {
            while (!X.weakCompareAndSet(o, i, i + 1)) { }
            while (!ARR.weakCompareAndSetPlain(arr, 0, i, i + 1)) { }
            while (!ai.weakCompareAndSetVolatile(i, i + 1)) { }
        }
        while (!S.weakCompareAndSet(o, null, "done")) { }
        System.out.println("SEMDIFF valid x=" + o.x + " arr=" + arr[0] + " ai=" + ai.get() + " s=" + o.s);
    }
}
