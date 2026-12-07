package dev.rewind.rt;

import java.util.Collections;
import java.util.List;
import java.util.Random;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CompletionException;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.ThreadFactory;
import java.util.concurrent.ThreadLocalRandom;
import java.util.concurrent.locks.LockSupport;
import java.util.function.Supplier;

/**
 * Static hook methods called by ASM-instrumented user/test bytecode.
 * Bootstrap-loaded (java.base dependencies only).
 */
public final class RewindHooks {
    private RewindHooks() {}

    private static String normalizeLoc(String owner, String sourceFile, int line) {
        if (sourceFile == null || sourceFile.isEmpty()) {
            return (owner == null ? "" : owner) + ":" + line;
        }
        if (owner != null) {
            int slash = owner.lastIndexOf('/');
            if (slash >= 0) {
                return owner.substring(0, slash + 1) + sourceFile + ":" + line;
            }
        }
        return sourceFile + ":" + line;
    }

    private static String fileLoc(String sourceFile, int line) {
        if (sourceFile == null || sourceFile.isEmpty()) {
            return ":" + line;
        }
        return sourceFile + ":" + line;
    }

    public static void onStep(String owner, String sourceFile, int line, String op) {
        if (!RewindScheduler.isActive()) return;
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null || sched.liveThreadCount <= 1) return;
        sched.checkStep(normalizeLoc(owner, sourceFile, line), op);
    }

    public static void onFieldAccess(String owner, String name, boolean isWrite, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) return;
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null || sched.liveThreadCount <= 1) return;
        sched.onFieldAccess(owner, name, isWrite, normalizeLoc(owner, sourceFile, line));
    }

    public static void onAtomicAccess(String owner, String methodName, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) return;
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.onAtomicAccess(owner, methodName, fileLoc(sourceFile, line));
        }
    }

    public static void monitorEnter(Object obj, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) return;
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.monitorEnter(obj, fileLoc(sourceFile, line));
        }
    }

    public static void monitorExit(Object obj, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) return;
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.monitorExit(obj, fileLoc(sourceFile, line));
        }
    }

    public static void objectWait(Object obj, String sourceFile, int line) throws InterruptedException {
        if (!RewindScheduler.isActive()) {
            obj.wait();
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.objectWait(obj, 0L, 0, fileLoc(sourceFile, line));
        }
    }

    public static void objectWait(Object obj, long timeoutMs, String sourceFile, int line) throws InterruptedException {
        if (!RewindScheduler.isActive()) {
            obj.wait(timeoutMs);
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.objectWait(obj, timeoutMs, 0, fileLoc(sourceFile, line));
        }
    }

    public static void objectWait(Object obj, long timeoutMs, int nanos, String sourceFile, int line) throws InterruptedException {
        if (!RewindScheduler.isActive()) {
            obj.wait(timeoutMs, nanos);
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.objectWait(obj, timeoutMs, nanos, fileLoc(sourceFile, line));
        }
    }

    public static void objectNotify(Object obj, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) {
            obj.notify();
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.objectNotify(obj, false, fileLoc(sourceFile, line));
        }
    }

    public static void objectNotifyAll(Object obj, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) {
            obj.notifyAll();
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.objectNotify(obj, true, fileLoc(sourceFile, line));
        }
    }

    public static void threadJoin(Thread target, String sourceFile, int line) throws InterruptedException {
        if (!RewindScheduler.isActive()) {
            target.join();
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.joinThread(target, 0L, 0, fileLoc(sourceFile, line));
        }
    }

    public static void threadJoin(Thread target, long millis, String sourceFile, int line) throws InterruptedException {
        if (!RewindScheduler.isActive()) {
            target.join(millis);
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.joinThread(target, millis, 0, fileLoc(sourceFile, line));
        }
    }

    public static void threadJoin(Thread target, long millis, int nanos, String sourceFile, int line) throws InterruptedException {
        if (!RewindScheduler.isActive()) {
            target.join(millis, nanos);
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.joinThread(target, millis, nanos, fileLoc(sourceFile, line));
        }
    }

    public static void threadSleep(long millis, String sourceFile, int line) throws InterruptedException {
        if (!RewindScheduler.isActive()) {
            Thread.sleep(millis);
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.sleep(millis, 0, fileLoc(sourceFile, line));
        }
    }

    public static void threadSleep(long millis, int nanos, String sourceFile, int line) throws InterruptedException {
        if (!RewindScheduler.isActive()) {
            Thread.sleep(millis, nanos);
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.sleep(millis, nanos, fileLoc(sourceFile, line));
        }
    }

    public static void timeUnitSleep(java.util.concurrent.TimeUnit unit, long timeout, String sourceFile, int line)
            throws InterruptedException {
        if (!RewindScheduler.isActive()) {
            unit.sleep(timeout);
            return;
        }
        if (timeout <= 0L) {
            return;
        }
        long ms = unit.toMillis(timeout);
        long totalNs = unit.toNanos(timeout);
        int ns = (ms == Long.MAX_VALUE || totalNs == Long.MAX_VALUE) ? 0 : (int) Math.max(0L, Math.min(999_999L, totalNs - ms * 1_000_000L));
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.sleep(ms, ns, fileLoc(sourceFile, line));
        }
    }

    public static void timeUnitTimedJoin(java.util.concurrent.TimeUnit unit, Thread target, long timeout, String sourceFile, int line)
            throws InterruptedException {
        if (!RewindScheduler.isActive()) {
            unit.timedJoin(target, timeout);
            return;
        }
        if (timeout <= 0L) {
            return;
        }
        long ms = unit.toMillis(timeout);
        long totalNs = unit.toNanos(timeout);
        int ns = (ms == Long.MAX_VALUE || totalNs == Long.MAX_VALUE) ? 0 : (int) Math.max(0L, Math.min(999_999L, totalNs - ms * 1_000_000L));
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.joinThread(target, ms, ns, fileLoc(sourceFile, line));
        }
    }

    public static void timeUnitTimedWait(java.util.concurrent.TimeUnit unit, Object obj, long timeout, String sourceFile, int line)
            throws InterruptedException {
        if (!RewindScheduler.isActive()) {
            unit.timedWait(obj, timeout);
            return;
        }
        if (timeout <= 0L) {
            return;
        }
        long ms = unit.toMillis(timeout);
        long totalNs = unit.toNanos(timeout);
        int ns = (ms == Long.MAX_VALUE || totalNs == Long.MAX_VALUE) ? 0 : (int) Math.max(0L, Math.min(999_999L, totalNs - ms * 1_000_000L));
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.objectWait(obj, ms, ns, fileLoc(sourceFile, line));
        }
    }

    public static void threadYield(String sourceFile, int line) {
        if (!RewindScheduler.isActive()) {
            Thread.yield();
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.yieldThread(fileLoc(sourceFile, line));
        }
    }

    public static void park(String sourceFile, int line) {
        if (!RewindScheduler.isActive()) {
            LockSupport.park();
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.park(-1L, false, fileLoc(sourceFile, line));
        }
    }

    public static void park(Object blocker, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) {
            LockSupport.park(blocker);
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.park(-1L, false, fileLoc(sourceFile, line));
        }
    }

    public static void parkNanos(long nanos, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) {
            LockSupport.parkNanos(nanos);
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.park(Math.max(0L, nanos), false, fileLoc(sourceFile, line));
        }
    }

    public static void parkNanos(Object blocker, long nanos, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) {
            LockSupport.parkNanos(blocker, nanos);
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.park(Math.max(0L, nanos), false, fileLoc(sourceFile, line));
        }
    }

    public static void parkUntil(long deadline, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) {
            LockSupport.parkUntil(deadline);
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.park(deadline, true, fileLoc(sourceFile, line));
        }
    }

    public static void parkUntil(Object blocker, long deadline, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) {
            LockSupport.parkUntil(blocker, deadline);
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.park(deadline, true, fileLoc(sourceFile, line));
        }
    }

    public static void unpark(Thread thread, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) {
            LockSupport.unpark(thread);
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.unpark(thread, fileLoc(sourceFile, line));
        }
    }

    public static long nanoTime() {
        if (!RewindScheduler.isActive()) return System.nanoTime();
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? sched.nanoTime() : System.nanoTime();
    }

    public static long currentTimeMillis() {
        if (!RewindScheduler.isActive()) return System.currentTimeMillis();
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? sched.currentTimeMillis() : System.currentTimeMillis();
    }

    public static long nextUserSeed() {
        if (!RewindScheduler.isActive()) return System.nanoTime();
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? sched.nextUserSeed() : System.nanoTime();
    }

    public static Random newRandom() {
        return new RewindRandom();
    }

    public static ThreadLocalRandom threadLocalRandom() {
        return ThreadLocalRandom.current();
    }

    public static int tlrNextInt(ThreadLocalRandom tlr) {
        if (!RewindScheduler.isActive()) return tlr.nextInt();
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? (int) sched.nextUserLong() : tlr.nextInt();
    }

    public static int tlrNextInt(ThreadLocalRandom tlr, int bound) {
        if (!RewindScheduler.isActive()) return tlr.nextInt(bound);
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? sched.nextUserInt(bound) : tlr.nextInt(bound);
    }

    public static int tlrNextInt(ThreadLocalRandom tlr, int origin, int bound) {
        if (!RewindScheduler.isActive()) return tlr.nextInt(origin, bound);
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) return tlr.nextInt(origin, bound);
        return origin + sched.nextUserInt(bound - origin);
    }

    public static long tlrNextLong(ThreadLocalRandom tlr) {
        if (!RewindScheduler.isActive()) return tlr.nextLong();
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? sched.nextUserLong() : tlr.nextLong();
    }

    public static long tlrNextLong(ThreadLocalRandom tlr, long bound) {
        if (!RewindScheduler.isActive()) return tlr.nextLong(bound);
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? sched.nextUserLongBound(bound) : tlr.nextLong(bound);
    }

    public static double tlrNextDouble(ThreadLocalRandom tlr) {
        if (!RewindScheduler.isActive()) return tlr.nextDouble();
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? sched.nextUserDouble() : tlr.nextDouble();
    }

    public static boolean tlrNextBoolean(ThreadLocalRandom tlr) {
        if (!RewindScheduler.isActive()) return tlr.nextBoolean();
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? (sched.nextUserLong() & 1L) != 0L : tlr.nextBoolean();
    }

    public static double mathRandom() {
        if (!RewindScheduler.isActive()) return Math.random();
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? sched.nextUserDouble() : Math.random();
    }

    public static void shuffle(List<?> list) {
        if (!RewindScheduler.isActive()) {
            Collections.shuffle(list);
            return;
        }
        Collections.shuffle(list, new RewindRandom());
    }

    public static int identityHashCode(Object obj) {
        if (!RewindScheduler.isActive()) return System.identityHashCode(obj);
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? sched.identityHashCode(obj) : System.identityHashCode(obj);
    }

    public static ExecutorService newExecutor(int nThreads) {
        return newFixedThreadPool(nThreads);
    }

    public static ExecutorService newFixedThreadPool(int nThreads) {
        if (!RewindScheduler.isActive()) return Executors.newFixedThreadPool(nThreads);
        return new RewindExecutor(nThreads, null);
    }

    public static ExecutorService newFixedThreadPool(int nThreads, ThreadFactory threadFactory) {
        if (!RewindScheduler.isActive()) return Executors.newFixedThreadPool(nThreads, threadFactory);
        return new RewindExecutor(nThreads, threadFactory);
    }

    public static ExecutorService newCachedThreadPool() {
        if (!RewindScheduler.isActive()) return Executors.newCachedThreadPool();
        return new RewindExecutor(64, null);
    }

    public static ExecutorService newCachedThreadPool(ThreadFactory threadFactory) {
        if (!RewindScheduler.isActive()) return Executors.newCachedThreadPool(threadFactory);
        return new RewindExecutor(64, threadFactory);
    }

    public static ExecutorService newSingleThreadExecutor() {
        if (!RewindScheduler.isActive()) return Executors.newSingleThreadExecutor();
        return new RewindExecutor(1, null);
    }

    public static ExecutorService newSingleThreadExecutor(ThreadFactory threadFactory) {
        if (!RewindScheduler.isActive()) return Executors.newSingleThreadExecutor(threadFactory);
        return new RewindExecutor(1, threadFactory);
    }

    public static ExecutorService newVirtualThreadPerTaskExecutor() {
        if (!RewindScheduler.isActive()) return Executors.newCachedThreadPool();
        return new RewindExecutor(64, null);
    }

    public static ScheduledExecutorService newScheduledThreadPool(int corePoolSize) {
        if (!RewindScheduler.isActive()) return Executors.newScheduledThreadPool(corePoolSize);
        return new RewindExecutor(Math.max(1, corePoolSize), null);
    }

    public static ScheduledExecutorService newScheduledThreadPool(int corePoolSize, java.util.concurrent.ThreadFactory threadFactory) {
        if (!RewindScheduler.isActive()) return Executors.newScheduledThreadPool(corePoolSize, threadFactory);
        return new RewindExecutor(Math.max(1, corePoolSize), threadFactory);
    }

    public static ScheduledExecutorService newSingleThreadScheduledExecutor() {
        if (!RewindScheduler.isActive()) return Executors.newSingleThreadScheduledExecutor();
        return new RewindExecutor(1, null);
    }

    public static ScheduledExecutorService newSingleThreadScheduledExecutor(java.util.concurrent.ThreadFactory threadFactory) {
        if (!RewindScheduler.isActive()) return Executors.newSingleThreadScheduledExecutor(threadFactory);
        return new RewindExecutor(1, threadFactory);
    }

    public static RewindExecutor commonPool() {
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null && RewindScheduler.isActive()) {
            return sched.getOrCreateCommonPool();
        }
        return null;
    }

    public static CompletableFuture<Void> cfRunAsync(Runnable runnable) {
        RewindExecutor pool = commonPool();
        if (pool == null) {
            return CompletableFuture.runAsync(runnable);
        }
        if (runnable == null) {
            throw new NullPointerException();
        }
        RewindCompletableFuture<Void> cf = new RewindCompletableFuture<>();
        pool.execute(() -> {
            try {
                runnable.run();
                cf.complete(null);
            } catch (RewindAbortError err) {
                cf.completeExceptionally(err);
                throw err;
            } catch (Throwable t) {
                cf.completeExceptionally(t instanceof CompletionException ? t : new CompletionException(t));
            }
        });
        return cf;
    }

    public static <U> CompletableFuture<U> cfSupplyAsync(Supplier<U> supplier) {
        RewindExecutor pool = commonPool();
        if (pool == null) {
            return CompletableFuture.supplyAsync(supplier);
        }
        if (supplier == null) {
            throw new NullPointerException();
        }
        RewindCompletableFuture<U> cf = new RewindCompletableFuture<>();
        pool.execute(() -> {
            try {
                cf.complete(supplier.get());
            } catch (RewindAbortError err) {
                cf.completeExceptionally(err);
                throw err;
            } catch (Throwable t) {
                cf.completeExceptionally(t instanceof CompletionException ? t : new CompletionException(t));
            }
        });
        return cf;
    }

    public static void onThreadBodyEnter() {
        if (!RewindScheduler.isActive()) return;
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.onThreadBodyEnter();
        }
    }

    public static void onThreadBodyExit() {
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.onThreadBodyExit();
        }
    }

    public static void onClinitEnter() {
        if (!RewindScheduler.isActive()) return;
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.onClinitEnter();
        }
    }

    public static void onClinitExit() {
        if (!RewindScheduler.isActive()) return;
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.onClinitExit();
        }
    }

    public static boolean lockHasQueuedThreads(java.util.concurrent.locks.ReentrantLock lock) {
        if (lock instanceof RewindReentrantLock) {
            return ((RewindReentrantLock) lock).rewindHasQueuedThreads();
        }
        return lock.hasQueuedThreads();
    }

    public static boolean lockHasQueuedThread(java.util.concurrent.locks.ReentrantLock lock, Thread thread) {
        if (lock instanceof RewindReentrantLock) {
            return ((RewindReentrantLock) lock).rewindHasQueuedThread(thread);
        }
        return lock.hasQueuedThread(thread);
    }

    public static int lockGetQueueLength(java.util.concurrent.locks.ReentrantLock lock) {
        if (lock instanceof RewindReentrantLock) {
            return ((RewindReentrantLock) lock).rewindGetQueueLength();
        }
        return lock.getQueueLength();
    }

    public static boolean semaphoreHasQueuedThreads(java.util.concurrent.Semaphore sem) {
        if (sem instanceof RewindSemaphore) {
            return ((RewindSemaphore) sem).rewindHasQueuedThreads();
        }
        return sem.hasQueuedThreads();
    }

    public static int semaphoreGetQueueLength(java.util.concurrent.Semaphore sem) {
        if (sem instanceof RewindSemaphore) {
            return ((RewindSemaphore) sem).rewindGetQueueLength();
        }
        return sem.getQueueLength();
    }

    public static void socketConnect(java.net.Socket socket, java.net.SocketAddress endpoint, String sourceFile, int line)
            throws java.io.IOException {
        if (RewindScheduler.isExternalBoundaryActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.onNetworkIo("socket.connect", fileLoc(sourceFile, line), String.valueOf(endpoint));
            }
        }
        socket.connect(endpoint);
    }

    public static void socketConnect(java.net.Socket socket, java.net.SocketAddress endpoint, int timeout, String sourceFile, int line)
            throws java.io.IOException {
        if (RewindScheduler.isExternalBoundaryActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.onNetworkIo("socket.connect", fileLoc(sourceFile, line), String.valueOf(endpoint));
            }
        }
        socket.connect(endpoint, timeout);
    }

    public static java.net.URLConnection urlOpenConnection(java.net.URL url, String sourceFile, int line)
            throws java.io.IOException {
        if (RewindScheduler.isExternalBoundaryActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.onNetworkIo("url.open", fileLoc(sourceFile, line), String.valueOf(url));
            }
        }
        return url.openConnection();
    }

    public static java.net.URLConnection urlOpenConnection(java.net.URL url, java.net.Proxy proxy, String sourceFile, int line)
            throws java.io.IOException {
        if (RewindScheduler.isExternalBoundaryActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.onNetworkIo("url.open", fileLoc(sourceFile, line), String.valueOf(url));
            }
        }
        return url.openConnection(proxy);
    }

    public static void onHttpSend(Object request, String sourceFile, int line) throws java.io.IOException {
        if (!RewindScheduler.isExternalBoundaryActive()) return;
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.onNetworkIo("http.send", fileLoc(sourceFile, line), String.valueOf(request));
        }
    }

    public static Process processBuilderStart(ProcessBuilder pb, String sourceFile, int line) throws java.io.IOException {
        RewindScheduler sched = RewindScheduler.isExternalBoundaryActive() ? RewindScheduler.current() : null;
        String loc = fileLoc(sourceFile, line);
        String cmd = pb.command() != null ? String.join(" ", pb.command()) : "";
        if (sched != null) {
            sched.onSubprocessBefore("subprocess.spawn", loc, cmd);
        }
        Process proc = pb.start();
        if (sched != null) {
            sched.trackSubprocess(proc, loc, cmd);
        }
        return proc;
    }

    public static Process runtimeExec(Runtime runtime, String command, String sourceFile, int line)
            throws java.io.IOException {
        RewindScheduler sched = RewindScheduler.isExternalBoundaryActive() ? RewindScheduler.current() : null;
        String loc = fileLoc(sourceFile, line);
        if (sched != null) {
            sched.onSubprocessBefore("subprocess.spawn", loc, command);
        }
        Process proc = runtime.exec(command);
        if (sched != null) {
            sched.trackSubprocess(proc, loc, command);
        }
        return proc;
    }

    public static Process runtimeExec(Runtime runtime, String command, String[] envp, String sourceFile, int line)
            throws java.io.IOException {
        RewindScheduler sched = RewindScheduler.isExternalBoundaryActive() ? RewindScheduler.current() : null;
        String loc = fileLoc(sourceFile, line);
        if (sched != null) {
            sched.onSubprocessBefore("subprocess.spawn", loc, command);
        }
        Process proc = runtime.exec(command, envp);
        if (sched != null) {
            sched.trackSubprocess(proc, loc, command);
        }
        return proc;
    }

    public static Process runtimeExec(Runtime runtime, String command, String[] envp, java.io.File dir, String sourceFile, int line)
            throws java.io.IOException {
        RewindScheduler sched = RewindScheduler.isExternalBoundaryActive() ? RewindScheduler.current() : null;
        String loc = fileLoc(sourceFile, line);
        if (sched != null) {
            sched.onSubprocessBefore("subprocess.spawn", loc, command);
        }
        Process proc = runtime.exec(command, envp, dir);
        if (sched != null) {
            sched.trackSubprocess(proc, loc, command);
        }
        return proc;
    }

    public static Process runtimeExec(Runtime runtime, String[] cmdarray, String sourceFile, int line)
            throws java.io.IOException {
        RewindScheduler sched = RewindScheduler.isExternalBoundaryActive() ? RewindScheduler.current() : null;
        String loc = fileLoc(sourceFile, line);
        String cmd = cmdarray != null ? String.join(" ", cmdarray) : "";
        if (sched != null) {
            sched.onSubprocessBefore("subprocess.spawn", loc, cmd);
        }
        Process proc = runtime.exec(cmdarray);
        if (sched != null) {
            sched.trackSubprocess(proc, loc, cmd);
        }
        return proc;
    }

    public static Process runtimeExec(Runtime runtime, String[] cmdarray, String[] envp, String sourceFile, int line)
            throws java.io.IOException {
        RewindScheduler sched = RewindScheduler.isExternalBoundaryActive() ? RewindScheduler.current() : null;
        String loc = fileLoc(sourceFile, line);
        String cmd = cmdarray != null ? String.join(" ", cmdarray) : "";
        if (sched != null) {
            sched.onSubprocessBefore("subprocess.spawn", loc, cmd);
        }
        Process proc = runtime.exec(cmdarray, envp);
        if (sched != null) {
            sched.trackSubprocess(proc, loc, cmd);
        }
        return proc;
    }

    public static Process runtimeExec(Runtime runtime, String[] cmdarray, String[] envp, java.io.File dir, String sourceFile, int line)
            throws java.io.IOException {
        RewindScheduler sched = RewindScheduler.isExternalBoundaryActive() ? RewindScheduler.current() : null;
        String loc = fileLoc(sourceFile, line);
        String cmd = cmdarray != null ? String.join(" ", cmdarray) : "";
        if (sched != null) {
            sched.onSubprocessBefore("subprocess.spawn", loc, cmd);
        }
        Process proc = runtime.exec(cmdarray, envp, dir);
        if (sched != null) {
            sched.trackSubprocess(proc, loc, cmd);
        }
        return proc;
    }
}
