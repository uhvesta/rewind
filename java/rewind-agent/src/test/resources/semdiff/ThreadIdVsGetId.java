// semdiff-min-jdk: 21
// A1:BC-07: Thread.threadId() is final and returns the real id; the agent rewrote it to the same hook as the
// overridable getId(), so a subclass override leaked into threadId(). getId() must still honour the override.
import java.util.function.ToLongFunction;

public class ThreadIdVsGetId {
    static class Odd extends Thread {
        @Override
        public long getId() {
            return -7L;
        }
    }

    public static void main(String[] args) throws Exception {
        Odd o = new Odd();
        System.out.println("SEMDIFF getId=" + o.getId() + " threadIdPositive=" + (o.threadId() > 0));
        Thread asThread = o;
        System.out.println("SEMDIFF via-Thread getId=" + asThread.getId() + " threadIdPositive=" + (asThread.threadId() > 0));
        ToLongFunction<Thread> tid = Thread::threadId;
        ToLongFunction<Thread> gid = Thread::getId;
        System.out.println("SEMDIFF mref threadIdPositive=" + (tid.applyAsLong(o) > 0) + " getId=" + gid.applyAsLong(o));
        Thread plain = new Thread(() -> { });
        System.out.println("SEMDIFF plain threadId==getId " + (plain.threadId() == plain.getId()));
        long[] seen = new long[2];
        Odd started = new Odd() {
            @Override
            public void run() {
                seen[0] = Thread.currentThread().getId();
                seen[1] = Thread.currentThread().threadId();
            }
        };
        started.start();
        started.join();
        System.out.println("SEMDIFF started getId=" + seen[0] + " threadIdPositive=" + (seen[1] > 0));
        Thread self = Thread.currentThread();
        System.out.println("SEMDIFF main threadId==getId " + (self.threadId() == self.getId()));
    }
}
