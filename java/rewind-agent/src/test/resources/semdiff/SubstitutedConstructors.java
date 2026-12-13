// A1:BC-01: the agent substitutes Rewind replacements for JDK classes (superclass, NEW, <init>, constructor handles).
// A subclass or call site using a constructor the replacement lacked failed with NoSuchMethodError. Every protected or
// unusual constructor below must behave exactly as without the agent. No network connections (unbound sockets only).
import java.io.FileDescriptor;
import java.io.FileInputStream;
import java.io.IOException;
import java.net.ServerSocket;
import java.net.Socket;
import java.net.SocketImpl;
import java.util.Random;
import java.util.Timer;
import java.util.TimerTask;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.LinkedBlockingQueue;
import java.util.concurrent.Phaser;
import java.util.concurrent.ThreadPoolExecutor;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.locks.ReentrantLock;
import java.util.function.Function;
import java.util.function.Supplier;

public class SubstitutedConstructors {
    static class Sock extends Socket {
        Sock() throws IOException {
            super((SocketImpl) null);
        }
    }

    static class Srv extends ServerSocket {
        Srv() throws IOException {
            super();
        }
    }

    static class NamedThread extends Thread {
        NamedThread(Runnable r) {
            super(null, r, "semdiff-thread", 0L);
        }
    }

    static class Pool extends ThreadPoolExecutor {
        Pool() {
            super(1, 1, 0L, TimeUnit.SECONDS, new LinkedBlockingQueue<Runnable>(),
                    Executors.defaultThreadFactory(), new ThreadPoolExecutor.AbortPolicy());
        }
    }

    static class FdIn extends FileInputStream {
        FdIn() {
            super(FileDescriptor.in);
        }
    }

    static class SeededRandom extends Random {
        SeededRandom() {
            super(42L);
        }
    }

    static class ChildPhaser extends Phaser {
        ChildPhaser(Phaser parent) {
            super(parent, 1);
        }
    }

    static class DaemonTimer extends Timer {
        DaemonTimer() {
            super("semdiff-timer", true);
        }
    }

    private interface Body {
        String run() throws Exception;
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
        check("socket(SocketImpl)", () -> {
            Sock s = new Sock();
            String r = "closed=" + s.isClosed() + " connected=" + s.isConnected() + " isSocket=" + (s instanceof Socket);
            s.close();
            return r + " closedAfter=" + s.isClosed();
        });
        check("serverSocket()", () -> {
            Srv s = new Srv();
            String r = "bound=" + s.isBound();
            s.close();
            return r + " closed=" + s.isClosed();
        });
        check("thread(group,runnable,name,stack)", () -> {
            int[] box = new int[1];
            NamedThread t = new NamedThread(() -> box[0] = 7);
            t.start();
            t.join();
            return "name=" + t.getName() + " ran=" + box[0];
        });
        check("threadPoolExecutor(7 args)", () -> {
            Pool p = new Pool();
            Future<Integer> f = p.submit(() -> 6 * 7);
            int v = f.get();
            p.shutdown();
            return "value=" + v + " terminated=" + p.awaitTermination(30, TimeUnit.SECONDS);
        });
        check("fileInputStream(FileDescriptor)", () -> {
            FdIn in = new FdIn();
            return "sameFd=" + (in.getFD() == FileDescriptor.in) + " valid=" + in.getFD().valid();
        });
        check("random(long)", () -> {
            SeededRandom r = new SeededRandom();
            return "ints=" + r.nextInt(1000) + "," + r.nextInt(1000) + " plain=" + new Random(42L).nextInt(1000);
        });
        check("phaser(parent,int)", () -> {
            Phaser parent = new Phaser();
            ChildPhaser child = new ChildPhaser(parent);
            String r = "parent=" + (child.getParent() == parent) + " unarrived=" + child.getUnarrivedParties();
            child.arriveAndDeregister();
            return r + " terminated=" + child.isTerminated();
        });
        check("timer(name,daemon)", () -> {
            DaemonTimer timer = new DaemonTimer();
            CountDownLatch done = new CountDownLatch(1);
            timer.schedule(new TimerTask() {
                @Override
                public void run() {
                    done.countDown();
                }
            }, 0L);
            boolean fired = done.await(30, TimeUnit.SECONDS);
            timer.cancel();
            return "fired=" + fired;
        });
        check("Thread::new", () -> {
            Function<Runnable, Thread> mk = Thread::new;
            int[] box = new int[1];
            Thread t = mk.apply(() -> box[0] = 3);
            t.start();
            t.join();
            Supplier<Thread> plain = Thread::new;
            return "ran=" + box[0] + " plainAlive=" + plain.get().isAlive();
        });
        check("ReentrantLock::new", () -> {
            Supplier<ReentrantLock> mk = ReentrantLock::new;
            Function<Boolean, ReentrantLock> fair = ReentrantLock::new;
            ReentrantLock l = mk.get();
            l.lock();
            try {
                return "held=" + l.isHeldByCurrentThread() + " fair=" + fair.apply(true).isFair();
            } finally {
                l.unlock();
            }
        });
    }
}
