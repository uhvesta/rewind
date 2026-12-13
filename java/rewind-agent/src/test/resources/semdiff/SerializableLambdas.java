// A1:BC-02: a serializable lambda's serialized form names its implementation method, and javac's
// $deserializeLambda$ only accepts the original one. The agent rewrote implementation handles (System::nanoTime ->
// a hook, Thread::new -> RewindThread::new), so deserialization threw. Serializable call sites keep their handle.
import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.ObjectInputStream;
import java.io.ObjectOutputStream;
import java.io.Serializable;
import java.util.concurrent.locks.ReentrantLock;
import java.util.function.Function;
import java.util.function.LongSupplier;
import java.util.function.Supplier;

public class SerializableLambdas {
    interface Clock extends LongSupplier, Serializable {
    }

    interface SSup<T> extends Supplier<T>, Serializable {
    }

    interface SFun<A, B> extends Function<A, B>, Serializable {
    }

    static final class Greeter implements Serializable {
        private static final long serialVersionUID = 1L;
        private final String name;

        Greeter(String name) {
            this.name = name;
        }

        String greet() {
            return "hello " + name;
        }
    }

    private interface Body {
        String run() throws Exception;
    }

    @SuppressWarnings("unchecked")
    static <T> T roundTrip(T o) throws Exception {
        ByteArrayOutputStream bos = new ByteArrayOutputStream();
        ObjectOutputStream oos = new ObjectOutputStream(bos);
        oos.writeObject(o);
        oos.close();
        return (T) new ObjectInputStream(new ByteArrayInputStream(bos.toByteArray())).readObject();
    }

    private static void check(String label, Body body) {
        String r;
        try {
            r = body.run();
        } catch (Throwable t) {
            r = "THREW " + t.getClass().getName();
        }
        System.out.println("SEMDIFF " + label + " " + r);
    }

    public static void main(String[] args) {
        check("System::nanoTime", () -> {
            Clock c = roundTrip((Clock) System::nanoTime);
            c.getAsLong();
            return "ok";
        });
        check("System::currentTimeMillis", () -> {
            Clock c = roundTrip((Clock) System::currentTimeMillis);
            return "ok positive=" + (c.getAsLong() > 0);
        });
        check("Thread::new", () -> {
            SSup<Thread> s = roundTrip((SSup<Thread>) Thread::new);
            Thread t = s.get();
            return "ok alive=" + t.isAlive();
        });
        check("ReentrantLock::new", () -> {
            SSup<ReentrantLock> s = roundTrip((SSup<ReentrantLock>) ReentrantLock::new);
            ReentrantLock l = s.get();
            l.lock();
            try {
                return "ok held=" + l.isHeldByCurrentThread();
            } finally {
                l.unlock();
            }
        });
        check("bound String::length", () -> {
            String word = "semdiff";
            SSup<Integer> s = roundTrip((SSup<Integer>) word::length);
            return "ok " + s.get();
        });
        check("bound Greeter::greet", () -> {
            Greeter g = new Greeter("rewind");
            SSup<String> s = roundTrip((SSup<String>) g::greet);
            return "ok " + s.get();
        });
        check("unbound String::toUpperCase", () -> {
            SFun<String, String> f = roundTrip((SFun<String, String>) String::toUpperCase);
            return "ok " + f.apply("abc");
        });
        check("intersection (Runnable & Serializable)", () -> {
            long[] box = new long[1];
            Runnable r = roundTrip((Runnable & Serializable) () -> {
                long t0 = System.nanoTime();
                long t1 = System.nanoTime();
                if (t1 - t0 < 0) {
                    throw new IllegalStateException("time went backwards");
                }
            });
            r.run();
            box[0] = 1;
            return "ok ran=" + box[0];
        });
        check("non-serializable System::nanoTime", () -> {
            LongSupplier c = System::nanoTime;
            long a = c.getAsLong();
            long b = c.getAsLong();
            return "ok monotonic=" + (b >= a);
        });
    }
}
