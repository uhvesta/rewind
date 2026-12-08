package dev.rewind.testtarget;

import java.time.Clock;
import java.time.Instant;
import java.time.LocalDate;
import java.time.ZoneId;
import java.util.Locale;
import java.util.TimeZone;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ForkJoinPool;

public final class PortabilityTarget {
    private static int sharedCounter = 0;

    private PortabilityTarget() {}

    public static void run() throws Exception {
        int cpus = Runtime.getRuntime().availableProcessors();
        ZoneId zoneId = ZoneId.systemDefault();
        TimeZone timeZone = TimeZone.getDefault();
        Locale locale = Locale.getDefault();
        ForkJoinPool common = ForkJoinPool.commonPool();

        if (cpus != 4) {
            throw new AssertionError("Expected virtual availableProcessors=4, got " + cpus);
        }
        if (!ZoneId.of("UTC").equals(zoneId)) {
            throw new AssertionError("Expected virtual ZoneId=UTC, got " + zoneId);
        }
        if (!"UTC".equals(timeZone.getID())) {
            throw new AssertionError("Expected virtual TimeZone=UTC, got " + timeZone.getID());
        }
        if (!Locale.ROOT.equals(locale)) {
            throw new AssertionError("Expected virtual Locale.ROOT, got " + locale);
        }
        if (common.getParallelism() != 3) {
            throw new AssertionError("Expected commonPool parallelism=3, got " + common.getParallelism());
        }

        Object lock = new Object();
        Thread t1 = new Thread(() -> {
            int localCpus = Runtime.getRuntime().availableProcessors();
            ZoneId z = ZoneId.systemDefault();
            Instant now = Instant.now();
            synchronized (lock) {
                sharedCounter += localCpus + (z.equals(ZoneId.of("UTC")) ? 1 : 0) + (now.getEpochSecond() > 0 ? 1 : 0);
            }
        }, "worker-1");

        Thread t2 = new Thread(() -> {
            TimeZone tz = TimeZone.getDefault();
            Locale loc = Locale.getDefault();
            LocalDate today = LocalDate.now();
            Clock clk = Clock.systemDefaultZone();
            synchronized (lock) {
                sharedCounter += ("UTC".equals(tz.getID()) ? 1 : 0)
                        + (Locale.ROOT.equals(loc) ? 1 : 0)
                        + (today.getYear() >= 2023 ? 1 : 0)
                        + (ZoneId.of("UTC").equals(clk.getZone()) ? 1 : 0);
            }
        }, "worker-2");

        CompletableFuture<Integer> fjTask = CompletableFuture.supplyAsync(() -> {
            int p = Runtime.getRuntime().availableProcessors();
            ZoneId z = ZoneId.systemDefault();
            return p + (ZoneId.of("UTC").equals(z) ? 10 : 0);
        }, common);

        t1.start();
        t2.start();
        t1.join();
        t2.join();
        int fjVal = fjTask.get();
        if (fjVal != 14) {
            throw new AssertionError("Expected fjVal=14, got " + fjVal);
        }
        if (sharedCounter != 10) {
            throw new AssertionError("Expected sharedCounter=10, got " + sharedCounter);
        }
    }

    public static volatile long blackhole = 0L;

    public static void slowPureJavaAfterStep() throws Exception {
        Thread helper = new Thread(() -> {
            synchronized (PortabilityTarget.class) {
                blackhole += 1L;
            }
        });
        helper.start();
        helper.join();

        // Pure-Java CPU-bound loop (no syscalls, no blocking); under -Xint this spans multiple 50ms watchdog ticks.
        long acc = 1L;
        for (long i = 1L; i <= 2_000_000L; i++) {
            acc = (acc * 6364136223846793005L + i) ^ (acc >>> 17);
        }
        blackhole = acc;
    }
}
