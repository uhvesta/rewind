// A1:BC-21: Executors.privilegedThreadFactory() was rewritten to the default thread factory, so threads lost the
// context class loader captured when the factory was made.
import java.net.URL;
import java.net.URLClassLoader;
import java.util.concurrent.Executors;
import java.util.concurrent.ThreadFactory;

public class PrivilegedThreadFactory {
    @SuppressWarnings("deprecation")
    public static void main(String[] args) throws Exception {
        ClassLoader orig = Thread.currentThread().getContextClassLoader();
        final ClassLoader custom = new URLClassLoader(new URL[0], orig);
        Thread.currentThread().setContextClassLoader(custom);
        ThreadFactory pf = Executors.privilegedThreadFactory();
        Thread.currentThread().setContextClassLoader(orig);
        final boolean[] seen = new boolean[1];
        Thread t = pf.newThread(new Runnable() {
            public void run() {
                seen[0] = Thread.currentThread().getContextClassLoader() == custom;
            }
        });
        t.start();
        t.join();
        System.out.println("SEMDIFF privileged ccl=" + seen[0] + " namePattern=" + t.getName().matches("pool-\\d+-thread-1")
                + " daemon=" + t.isDaemon() + " priority=" + t.getPriority());
    }
}
