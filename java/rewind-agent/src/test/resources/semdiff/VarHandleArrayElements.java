// semdiff-min-jdk: 9
// semdiff-modes: inactive,active,active-stale,active-race
// A1:BC-11: stale-read history of an array-element VarHandle was keyed by (array, handle), without the index, so
// a read of arr[1] could return a value only ever stored in arr[0]. Here a writer only stores into arr[0] (and an
// AtomicIntegerArray's element 0) and a reader only reads element 1: on any JVM, under any memory model, the reader
// sees 0. The output does not depend on the schedule.
import java.lang.invoke.MethodHandles;
import java.lang.invoke.VarHandle;
import java.util.concurrent.atomic.AtomicIntegerArray;

public class VarHandleArrayElements {
    static final VarHandle AH = MethodHandles.arrayElementVarHandle(int[].class);
    static final VarHandle LH = MethodHandles.arrayElementVarHandle(long[].class);
    static final VarHandle RH = MethodHandles.arrayElementVarHandle(Object[].class);

    public static void main(String[] args) throws Exception {
        for (int round = 0; round < 6; round++) {
            final int[] arr = new int[2];
            final long[] larr = new long[3];
            final Object[] rarr = new Object[2];
            final int[] bad = new int[3];
            Thread w = new Thread(new Runnable() {
                public void run() {
                    for (int i = 1; i <= 40; i++) {
                        AH.set(arr, 0, i);
                        LH.setRelease(larr, 2, (long) i);
                        RH.setOpaque(rarr, 0, "v" + i);
                    }
                }
            });
            Thread r = new Thread(new Runnable() {
                public void run() {
                    for (int i = 0; i < 40; i++) {
                        if ((int) AH.get(arr, 1) != 0) bad[0]++;
                        if ((long) LH.getAcquire(larr, 1) != 0L) bad[1]++;
                        if (RH.getOpaque(rarr, 1) != null) bad[2]++;
                    }
                }
            });
            w.start();
            r.start();
            w.join();
            r.join();
            System.out.println("SEMDIFF round " + round + " int[1]!=0:" + bad[0] + " long[1]!=0:" + bad[1]
                    + " Object[1]!=null:" + bad[2] + " final=" + arr[0] + "," + arr[1] + " " + larr[2]);
        }
        final AtomicIntegerArray aia = new AtomicIntegerArray(2);
        final int[] bad2 = new int[1];
        Thread w2 = new Thread(new Runnable() { public void run() { for (int i = 1; i <= 40; i++) aia.lazySet(0, i); } });
        Thread r2 = new Thread(new Runnable() { public void run() { for (int i = 0; i < 40; i++) if (aia.get(1) != 0) bad2[0]++; } });
        w2.start(); r2.start(); w2.join(); r2.join();
        System.out.println("SEMDIFF atomicArray index1NonZero=" + bad2[0] + " final=" + aia.get(0));
    }
}
