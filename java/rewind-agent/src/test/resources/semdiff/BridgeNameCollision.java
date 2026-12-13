/**
 * A1:BC-15: a class that already declares a method named like a generated location bridge ($rewind$<hook>$<n>)
 * must still load: the transformer must not emit a duplicate method.
 */
public class BridgeNameCollision {
    interface SleepFn {
        void sleep(long ms) throws InterruptedException;
    }

    interface Notifier {
        void notifyIt(Object o);
    }

    static int calls;

    static void $rewind$threadSleep$0(long x) {
        calls += (int) x;
    }

    static void $rewind$objectNotifyAll$1(Object o) {
        calls += 100;
    }

    public static void main(String[] args) throws Exception {
        SleepFn f = Thread::sleep;
        f.sleep(1);
        $rewind$threadSleep$0(5);
        Object lock = new Object();
        Notifier n = Object::notifyAll;
        synchronized (lock) {
            n.notifyIt(lock);
        }
        $rewind$objectNotifyAll$1(lock);
        System.out.println("SEMDIFF userMethodsNamedLikeBridges calls=" + calls);
    }
}
