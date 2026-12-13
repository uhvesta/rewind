// A1:BC-05: x.hashCode() / Object::hashCode on a null receiver must throw NullPointerException under the agent
// (it was rewritten to the null-tolerant Objects.hashCode helper and returned 0). The remaining probes cover the
// neighbouring receiver-to-static rewrites: each must fail exactly as the original instruction does.
import java.util.function.ToIntFunction;

public class NullReceiverHashCode {
    interface I { }

    interface Body {
        Object run() throws Throwable;
    }

    static void probe(String label, Body b) {
        String r;
        try {
            r = "returned " + b.run();
        } catch (Throwable e) {
            r = e.getClass().getSimpleName();
        }
        System.out.println("SEMDIFF " + label + " " + r);
    }

    public static void main(String[] args) {
        final Object x = args.length > 5 ? "x" : null;
        final I i = null;
        final String s = null;
        final ToIntFunction<Object> f = Object::hashCode;
        final ToIntFunction<I> fi = I::hashCode;
        probe("virtual", () -> x.hashCode());
        probe("iface", () -> i.hashCode());
        probe("mref", () -> f.applyAsInt(x));
        probe("iface-mref", () -> fi.applyAsInt(i));
        probe("string", () -> s.hashCode());
        probe("objects", () -> java.util.Objects.hashCode(x));
        probe("arrays", () -> java.util.Arrays.hashCode(new Object[] {null, null}));
        final Thread t = args.length > 5 ? Thread.currentThread() : null;
        probe("thread-getId", () -> t.getId());
        probe("thread-isAlive", () -> t.isAlive());
        probe("thread-getState", () -> t.getState());
        probe("thread-interrupt", () -> { t.interrupt(); return "ok"; });
        probe("thread-join", () -> { t.join(); return "ok"; });
        probe("thread-join-timed", () -> { t.join(-1L); return "ok"; });
        final Thread self = Thread.currentThread();
        probe("thread-join-negative", () -> { self.join(-1L); return "ok"; });
        probe("object-notify", () -> { x.notify(); return "ok"; });
        probe("object-notifyAll", () -> { x.notifyAll(); return "ok"; });
        probe("object-wait", () -> { x.wait(); return "ok"; });
        final java.util.List<Object> l = args.length > 5 ? new java.util.ArrayList<Object>() : null;
        probe("list-hashCode", () -> l.hashCode());
        final java.util.Map<Object, Object> m = args.length > 5 ? new java.util.HashMap<Object, Object>() : null;
        probe("map-hashCode", () -> m.hashCode());
        final java.security.SecureRandom sr = args.length > 5 ? new java.security.SecureRandom() : null;
        probe("securerandom-nextInt", () -> sr.nextInt());
        probe("securerandom-nextInt-bound0", () -> sr.nextInt(0));
        probe("securerandom-nextLong", () -> sr.nextLong());
        probe("securerandom-nextBytes", () -> { sr.nextBytes(new byte[2]); return "ok"; });
        final Runtime rt = args.length > 5 ? Runtime.getRuntime() : null;
        probe("runtime-availableProcessors", () -> rt.availableProcessors() > 0);
        final java.util.TimerTask tt = args.length > 5 ? new java.util.TimerTask() { public void run() { } } : null;
        probe("timertask-cancel", () -> tt.cancel());
    }
}
