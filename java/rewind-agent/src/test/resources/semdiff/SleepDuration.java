// semdiff-min-jdk: 21
// semdiff-modes: inactive,active,active-stale
import java.time.Duration;
import java.util.concurrent.CountDownLatch;

/** A1:BC-16: Thread.sleep(Duration) / Thread.join(Duration) (JDK 19+) must sleep and join in (virtual) time. */
public class SleepDuration {
    public static void main(String[] args) throws Exception {
        long t0 = System.nanoTime();
        Thread.sleep(Duration.ofMillis(30));
        System.out.println("SEMDIFF sleptAtLeast30ms=" + (System.nanoTime() - t0 >= 30_000_000L));

        t0 = System.nanoTime();
        Thread.sleep(Duration.ofNanos(1_500_000L));
        System.out.println("SEMDIFF subMilliSleptAtLeast1_5ms=" + (System.nanoTime() - t0 >= 1_500_000L));

        Thread.sleep(Duration.ZERO);
        Thread.currentThread().interrupt();
        Thread.sleep(Duration.ofSeconds(-1));
        System.out.println("SEMDIFF negativeSleepKeepsInterrupt=" + Thread.interrupted());
        Thread.currentThread().interrupt();
        try {
            Thread.sleep(Duration.ofMillis(1));
            System.out.println("SEMDIFF interruptedSleep=returned");
        } catch (InterruptedException e) {
            System.out.println("SEMDIFF interruptedSleep=InterruptedException flag=" + Thread.interrupted());
        }
        try {
            Thread.sleep((Duration) null);
        } catch (NullPointerException e) {
            System.out.println("SEMDIFF nullSleep=NPE");
        }

        Thread unstarted = new Thread(() -> { });
        try {
            unstarted.join(Duration.ofMillis(1));
            System.out.println("SEMDIFF joinNew=returned");
        } catch (IllegalThreadStateException e) {
            System.out.println("SEMDIFF joinNew=IllegalThreadStateException");
        }

        CountDownLatch release = new CountDownLatch(1);
        Thread waiter = new Thread(() -> {
            try {
                release.await();
            } catch (InterruptedException ignored) {
            }
        });
        waiter.start();
        t0 = System.nanoTime();
        boolean early = waiter.join(Duration.ofMillis(20));
        System.out.println("SEMDIFF joinTimedOut=" + !early
                + " waitedAtLeast20ms=" + (System.nanoTime() - t0 >= 20_000_000L));
        System.out.println("SEMDIFF joinZero=" + waiter.join(Duration.ZERO)
                + " joinNegative=" + waiter.join(Duration.ofSeconds(-5)));
        release.countDown();
        System.out.println("SEMDIFF joinSaturated=" + waiter.join(Duration.ofSeconds(Long.MAX_VALUE)));
        System.out.println("SEMDIFF joinTerminated=" + waiter.join(Duration.ZERO));

        Thread sleeper = new Thread(() -> {
            try {
                Thread.sleep(Duration.ofMillis(20));
            } catch (InterruptedException ignored) {
            }
        });
        sleeper.start();
        System.out.println("SEMDIFF joinSleeper=" + sleeper.join(Duration.ofSeconds(5)));
    }
}
