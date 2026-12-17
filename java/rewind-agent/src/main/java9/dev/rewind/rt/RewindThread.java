package dev.rewind.rt;

/**
 * Java 9+ MRJAR {@link Thread} subclass adding the 5-argument {@code inheritThreadLocals} constructor.
 */
public class RewindThread extends Thread {

    private volatile boolean virtualThread = false;
    private volatile boolean internalJvmBypass = false;
    private volatile boolean exiting = false;
    /** Thread-body frames active on this thread (outermost run() plus nested overrides); owner thread only. */
    private int bodyFrameDepth = 0;
    /** Nesting depth inside scheduler-internal Condition.await() calls; owner thread only. */
    private int schedulerInternalDepth = 0;
    private String callLoc = "";

    public RewindThread() {
        super();
        applySessionDefaultName();
    }

    public RewindThread(Runnable target) {
        super(target);
        applySessionDefaultName();
    }

    public RewindThread(String name) {
        super(name);
    }

    public RewindThread(Runnable target, String name) {
        super(target, name);
    }

    public RewindThread(ThreadGroup group, Runnable target) {
        super(group, target);
        applySessionDefaultName();
    }

    private void applySessionDefaultName() {
        RewindScheduler sched = RewindScheduler.isActive() ? RewindScheduler.current() : null;
        if (sched != null) {
            super.setName("Thread-" + sched.nextDefaultThreadSerial());
        }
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

    final Thread.State rewindRawThreadState() {
        return super.getState();
    }

    final long rewindRawThreadId() {
        return super.getId();
    }

    final boolean rewindRawIsInterrupted() {
        return super.isInterrupted();
    }

    void enterSchedulerInternal() {
        schedulerInternalDepth++;
    }

    void exitSchedulerInternal() {
        if (schedulerInternalDepth > 0) {
            schedulerInternalDepth--;
        }
    }

    boolean isInSchedulerInternal() {
        return schedulerInternalDepth > 0;
    }

    void enterBodyFrame() {
        bodyFrameDepth++;
    }

    void exitBodyFrame() {
        if (bodyFrameDepth > 0 && --bodyFrameDepth == 0) {
            markExiting();
        }
    }

    boolean isOutermostBodyFrame() {
        return bodyFrameDepth == 1;
    }

    /**
     * What the JVM does for an exception leaving run(), done while this thread still holds its scheduler turn:
     * the thread's handler, else its ThreadGroup (which falls back to the default handler). Like the JVM, an
     * exception thrown by the handler itself is ignored.
     */
    void dispatchUncaughtUnderTurn(Throwable t) {
        Thread.UncaughtExceptionHandler ueh = getUncaughtExceptionHandler();
        if (ueh != null) {
            try {
                ueh.uncaughtException(this, t);
            } catch (Throwable ignored) {
                // Ignored like the JVM does (RewindAbortError: unwound cleanly on abort)
            }
        }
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
        if (internalJvmBypass || exiting) {
            return;
        }
        Thread.State rawState = rewindRawThreadState();
        if (rawState == Thread.State.NEW || rawState == Thread.State.TERMINATED) {
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null && RewindScheduler.isActive()) {
            sched.onThreadInterrupted(this);
        }
    }

    @Override
    public boolean isInterrupted() {
        if (super.isInterrupted()) {
            return true;
        }
        if (internalJvmBypass) {
            return false;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null && sched.hasPendingSchedulerInterrupt(this)) {
            return true;
        }
        return super.isInterrupted();
    }

    @Override
    public void run() {
        if (Thread.currentThread() != this || bodyFrameDepth > 0) {
            // Not this thread's outermost body frame: a subclass override's super.run(), or a plain synchronous
            // call on some other Thread object. Behave exactly like Thread.run(): no hooks, exceptions propagate.
            super.run();
            return;
        }
        boolean active = RewindScheduler.isActive() && !internalJvmBypass;
        if (active) {
            RewindHooks.onThreadBodyEnter();
        } else {
            enterBodyFrame();
        }
        boolean enteredBypassInternal = internalJvmBypass;
        if (enteredBypassInternal) {
            RewindScheduler.enterSchedulerInternal();
        }
        try {
            super.run();
        } catch (RewindAbortError ignored) {
            // Unwound cleanly on abort/deadlock/timeout
        } catch (Throwable t) {
            if (!internalJvmBypass && (active || RewindScheduler.isActive())) {
                // Dispatch UncaughtExceptionHandler while still holding the scheduler token so
                // handlers run deterministically before onThreadBodyExit() releases the turn.
                dispatchUncaughtUnderTurn(t);
            } else {
                throw t;
            }
        } finally {
            if (enteredBypassInternal) {
                RewindScheduler.exitSchedulerInternal();
            }
            markExiting();
            if (!internalJvmBypass && (active || RewindScheduler.isActive())) {
                RewindHooks.onThreadBodyExit();
            } else {
                exitBodyFrame();
            }
        }
    }
}
