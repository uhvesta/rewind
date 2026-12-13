// semdiff-min-jdk: 16
// semdiff-modes: inactive,active,active-stale,active-race
// A1:BC-06: under staleReads the agent inserted a synthetic VarHandle.get with an Object-returning descriptor before
// every set*, so an exact handle (withInvokeExactBehavior) threw WrongMethodTypeException ("()int but found ()Object").
// Every write and read below must behave exactly as without the agent, including the failures an exact handle
// reports for a mismatched call site.
import java.lang.invoke.MethodHandles;
import java.lang.invoke.VarHandle;

public class ExactVarHandles {
    static int x;
    volatile long y;
    String s;

    interface Body {
        Object run() throws Throwable;
    }

    static void probe(String label, Body b) {
        String r;
        try {
            r = "ok " + b.run();
        } catch (Throwable t) {
            r = "threw " + t.getClass().getName();
        }
        System.out.println("SEMDIFF " + label + " " + r);
    }

    public static void main(String[] args) throws Throwable {
        MethodHandles.Lookup l = MethodHandles.lookup();
        VarHandle sx = l.findStaticVarHandle(ExactVarHandles.class, "x", int.class).withInvokeExactBehavior();
        VarHandle iy = l.findVarHandle(ExactVarHandles.class, "y", long.class).withInvokeExactBehavior();
        VarHandle is = l.findVarHandle(ExactVarHandles.class, "s", String.class).withInvokeExactBehavior();
        VarHandle ai = MethodHandles.arrayElementVarHandle(int[].class).withInvokeExactBehavior();
        VarHandle ur = l.unreflectVarHandle(ExactVarHandles.class.getDeclaredField("s")).withInvokeExactBehavior();
        VarHandle back = sx.withInvokeBehavior();
        ExactVarHandles o = new ExactVarHandles();
        int[] a = new int[4];
        probe("static.set", () -> { sx.set(42); return x; });
        probe("static.get", () -> (int) sx.get());
        probe("static.setRelease", () -> { sx.setRelease(43); return x; });
        probe("static.setOpaque", () -> { sx.setOpaque(44); return x; });
        probe("static.cas", () -> (boolean) sx.compareAndSet(44, 45) + " " + x);
        probe("static.getAndAdd", () -> (int) sx.getAndAdd(5) + " " + x);
        probe("inst.setVolatile", () -> { iy.setVolatile(o, 7L); return o.y; });
        probe("inst.getAndAdd", () -> (long) iy.getAndAdd(o, 1L) + " " + o.y);
        probe("inst.cae", () -> (long) iy.compareAndExchange(o, 8L, 9L) + " " + o.y);
        probe("ref.set", () -> { is.set(o, "a"); return o.s; });
        probe("ref.getAndSet", () -> (String) is.getAndSet(o, "b") + " " + o.s);
        probe("unreflected.set", () -> { ur.set(o, "c"); return o.s; });
        probe("array.set", () -> { ai.set(a, 0, 10); ai.set(a, 1, 11); return a[0] + "," + a[1]; });
        probe("array.setVolatile", () -> { ai.setVolatile(a, 0, 20); return (int) ai.getVolatile(a, 0) + "," + (int) ai.getVolatile(a, 1); });
        probe("array.oob", () -> { ai.set(a, 9, 1); return "no"; });
        // Exact handles reject a call site whose type differs; the agent must not change that either way.
        probe("exact.mismatch.set", () -> { sx.set((Object) Integer.valueOf(1)); return x; });
        probe("exact.mismatch.get", () -> (Object) sx.get());
        probe("invokeBehavior.set", () -> { back.set((Object) Integer.valueOf(46)); return x; });
        probe("hasExact", () -> sx.hasInvokeExactBehavior() + " " + back.hasInvokeExactBehavior());
    }
}
