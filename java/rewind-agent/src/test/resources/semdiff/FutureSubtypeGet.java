// semdiff-modes: inactive,active,active-stale
import java.util.concurrent.Callable;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.Future;
import java.util.concurrent.FutureTask;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;

/**
 * A1:BC-17: Future.get() called through a static owner that is a Future subtype (FutureTask subclass, custom Future
 * interface, CompletableFuture subclass) must wait cooperatively, and an overriding get() must keep its own meaning.
 */
public class FutureSubtypeGet {
    static class MyTask<V> extends FutureTask<V> {
        MyTask(Callable<V> c) {
            super(c);
        }
    }

    /** Overrides get(): never blocks, answers on its own. */
    static class EagerTask extends FutureTask<Integer> {
        EagerTask() {
            super(new Callable<Integer>() {
                public Integer call() {
                    return 1;
                }
            });
        }

        @Override
        public Integer get() {
            return 7;
        }
    }

    interface MyFuture<V> extends Future<V> {
    }

    static class Wrap<V> implements MyFuture<V> {
        final FutureTask<V> d;

        Wrap(FutureTask<V> d) {
            this.d = d;
        }

        public boolean cancel(boolean b) {
            return d.cancel(b);
        }

        public boolean isCancelled() {
            return d.isCancelled();
        }

        public boolean isDone() {
            return d.isDone();
        }

        public V get() throws InterruptedException, ExecutionException {
            return d.get();
        }

        public V get(long t, TimeUnit u) throws InterruptedException, ExecutionException, TimeoutException {
            return d.get(t, u);
        }
    }

    /** A custom future that never blocks in a JDK primitive. */
    static class Constant implements MyFuture<String> {
        public boolean cancel(boolean b) {
            return false;
        }

        public boolean isCancelled() {
            return false;
        }

        public boolean isDone() {
            return false;
        }

        public String get() {
            return "constant";
        }

        public String get(long t, TimeUnit u) {
            return "constant-timed";
        }
    }

    static class MyCf<V> extends CompletableFuture<V> {
    }

    static Callable<Integer> value(final int v) {
        return new Callable<Integer>() {
            public Integer call() {
                Thread.yield();
                return v;
            }
        };
    }

    public static void main(String[] args) throws Exception {
        MyTask<Integer> task = new MyTask<Integer>(value(41));
        new Thread(task).start();
        System.out.println("SEMDIFF subclassGet=" + task.get());

        MyTask<Integer> timed = new MyTask<Integer>(value(43));
        new Thread(timed).start();
        System.out.println("SEMDIFF subclassTimedGet=" + timed.get(10, TimeUnit.SECONDS));

        MyTask<Integer> never = new MyTask<Integer>(value(0));
        try {
            never.get(20, TimeUnit.MILLISECONDS);
            System.out.println("SEMDIFF subclassTimeout=returned");
        } catch (TimeoutException e) {
            System.out.println("SEMDIFF subclassTimeout=TimeoutException");
        }

        MyTask<Integer> failing = new MyTask<Integer>(new Callable<Integer>() {
            public Integer call() {
                throw new IllegalStateException("boom");
            }
        });
        new Thread(failing).start();
        try {
            failing.get();
        } catch (ExecutionException e) {
            System.out.println("SEMDIFF subclassFailure=" + e.getCause());
        }

        FutureTask<Integer> inner = new FutureTask<Integer>(value(42));
        MyFuture<Integer> w = new Wrap<Integer>(inner);
        new Thread(inner).start();
        System.out.println("SEMDIFF customIfaceGet=" + w.get());

        EagerTask eager = new EagerTask();
        System.out.println("SEMDIFF overridingGet=" + eager.get() + " done=" + eager.isDone());

        Constant c = new Constant();
        MyFuture<String> cf = c;
        System.out.println("SEMDIFF neverBlocking=" + c.get() + "," + cf.get() + "," + cf.get(1, TimeUnit.NANOSECONDS));

        final MyCf<String> mine = new MyCf<String>();
        new Thread(new Runnable() {
            public void run() {
                Thread.yield();
                mine.complete("cf-sub");
            }
        }).start();
        System.out.println("SEMDIFF completableSubclassGet=" + mine.get());
    }
}
