package dev.rewind.rt;

/**
 * Java 9+ MRJAR {@link Thread} subclass adding the 5-argument {@code inheritThreadLocals} constructor.
 */
public class RewindThread extends Thread {

    private volatile boolean virtualThread = false;
    private volatile boolean internalJvmBypass = false;
    private volatile boolean exiting = false;
    private String callLoc = "";

    public RewindThread() {
        super();
    }

    public RewindThread(Runnable target) {
        super(target);
    }

    public RewindThread(String name) {
        super(name);
    }

    public RewindThread(Runnable target, String name) {
        super(target, name);
    }

    public RewindThread(ThreadGroup group, Runnable target) {
        super(group, target);
    }

    public RewindThread(ThreadGroup group, String name) {
        super(group, name);
    }

    public RewindThread(ThreadGroup group, Runnable target, String name) {
        super(group, target, name);
    }

    public RewindThread(ThreadGroup group, Runnable target, String name, long stackSize) {
        super(group, target, name, stackSize);
    }

    public RewindThread(ThreadGroup group, Runnable target, String name, long stackSize, boolean inheritThreadLocals) {
        super(group, target, name, stackSize, inheritThreadLocals);
    }

    public boolean isVirtualFlag() {
        return virtualThread;
    }

    public void setVirtualFlag(boolean virtualThread) {
        this.virtualThread = virtualThread;
    }

    public boolean isInternalJvmBypass() {
        return internalJvmBypass;
    }

    public void setInternalJvmBypass(boolean internalJvmBypass) {
        this.internalJvmBypass = internalJvmBypass;
    }

    public String getCallLoc() {
        return callLoc;
    }

    public void setCallLoc(String callLoc) {
        this.callLoc = callLoc == null ? "" : callLoc;
    }

    public void markExiting() {
        this.exiting = true;
    }

    public boolean isExiting() {
        return exiting;
    }

    @Override
    public void start() {
        if (internalJvmBypass) {
            super.start();
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null && RewindScheduler.isActive()) {
            sched.startThread(this, super::start);
        } else {
            super.start();
        }
    }

    @Override
    public void interrupt() {
        super.interrupt();
        if (internalJvmBypass) {
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null && RewindScheduler.isActive()) {
            sched.onThreadInterrupted(this);
        }
    }

    @Override
    public void run() {
        boolean active = RewindScheduler.isActive() && !internalJvmBypass;
        if (active) {
            RewindHooks.onThreadBodyEnter();
        }
        try {
            super.run();
        } catch (RewindAbortError ignored) {
            // Unwound cleanly on abort/deadlock/timeout
        } catch (Throwable t) {
            if (!internalJvmBypass && (active || RewindScheduler.isActive())) {
                // Dispatch UncaughtExceptionHandler while still holding the scheduler token so
                // handlers run deterministically before onThreadBodyExit() releases the turn.
                Thread.UncaughtExceptionHandler ueh = getUncaughtExceptionHandler();
                if (ueh != null) {
                    try {
                        ueh.uncaughtException(this, t);
                    } catch (RewindAbortError ignored) {
                        // Unwound cleanly on abort
                    }
                }
            } else {
                throw t;
            }
        } finally {
            markExiting();
            if (!internalJvmBypass && (active || RewindScheduler.isActive())) {
                RewindHooks.onThreadBodyExit();
            }
        }
    }
}
