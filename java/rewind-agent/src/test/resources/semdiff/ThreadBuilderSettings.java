// semdiff-min-jdk: 21
// A1:BC-08: Thread.Builder unstarted/start/factory are rewritten to RewindHooks; the thread they return must carry
// every builder setting (name and counter, group, priority, daemon, uncaught-exception handler, virtual flag).
// Not covered here: inheritInheritableThreadLocals(false) under an active session (see F-JVMSEM-08).
import java.util.concurrent.ThreadFactory;

public class ThreadBuilderSettings {
    public static void main(String[] args) throws Exception {
        ThreadGroup g = new ThreadGroup("fx-group");
        Thread.UncaughtExceptionHandler h = (th, ex) -> { };
        Thread.Builder.OfPlatform b = Thread.ofPlatform().priority(3).group(g).name("fx-", 5).daemon(true)
                .uncaughtExceptionHandler(h);
        Thread t = b.unstarted(() -> { });
        System.out.println("SEMDIFF unstarted priority=" + t.getPriority() + " group=" + t.getThreadGroup().getName()
                + " name=" + t.getName() + " daemon=" + t.isDaemon() + " virtual=" + t.isVirtual()
                + " ueh=" + (t.getUncaughtExceptionHandler() == h));
        Thread t2 = b.unstarted(() -> { });
        System.out.println("SEMDIFF unstarted-second name=" + t2.getName() + " priority=" + t2.getPriority());
        Thread plainUnnamed = Thread.ofPlatform().unstarted(() -> { });
        System.out.println("SEMDIFF unnamed ueh-is-group=" + (plainUnnamed.getUncaughtExceptionHandler() == plainUnnamed.getThreadGroup())
                + " group=" + plainUnnamed.getThreadGroup().getName() + " daemon=" + plainUnnamed.isDaemon());
        Thread f = Thread.ofPlatform().priority(7).name("fac").factory().newThread(() -> { });
        System.out.println("SEMDIFF factory priority=" + f.getPriority() + " name=" + f.getName());
        ThreadFactory cf = Thread.ofPlatform().group(g).name("cf-", 0).factory();
        Thread f1 = cf.newThread(() -> { });
        Thread f2 = cf.newThread(() -> { });
        System.out.println("SEMDIFF factory-counter " + f1.getName() + "," + f2.getName() + " group=" + f2.getThreadGroup().getName());
        Thread s = Thread.ofPlatform().priority(2).name("st").start(() -> { });
        int sp = s.getPriority();
        s.join();
        System.out.println("SEMDIFF start priority=" + sp + " name=" + s.getName());
        Thread v = Thread.ofVirtual().name("vt").unstarted(() -> { });
        System.out.println("SEMDIFF virtual isVirtual=" + v.isVirtual() + " name=" + v.getName() + " daemon=" + v.isDaemon());
        Thread vu = Thread.ofVirtual().unstarted(() -> { });
        System.out.println("SEMDIFF virtual-unnamed isVirtual=" + vu.isVirtual() + " name=[" + vu.getName() + "]");
        Thread vf = Thread.ofVirtual().name("vf-", 1).factory().newThread(() -> { });
        System.out.println("SEMDIFF virtual-factory isVirtual=" + vf.isVirtual() + " name=" + vf.getName() + " daemon=" + vf.isDaemon());
        String[] seen = new String[1];
        Thread vs = Thread.ofVirtual().name("vs").start(() -> seen[0] = Thread.currentThread().getName());
        vs.join();
        System.out.println("SEMDIFF virtual-start name=" + seen[0]);
    }
}
