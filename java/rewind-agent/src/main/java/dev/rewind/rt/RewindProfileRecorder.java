package dev.rewind.rt;

import java.io.BufferedWriter;
import java.io.IOException;
import java.lang.reflect.Array;
import java.lang.reflect.InvocationHandler;
import java.lang.reflect.Method;
import java.lang.reflect.Proxy;
import java.nio.charset.StandardCharsets;
import java.nio.file.AtomicMoveNotSupportedException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.nio.file.StandardCopyOption;
import java.time.Duration;
import java.time.Instant;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicLong;

/**
 * Tier 1 lightweight fail-only profiler ({@code mode=profile}).
 *
 * <p>Uses only {@code java.base} direct imports and reflection for MXBeans, JFR,
 * and {@code sun.misc.Signal}. Maintains a strictly bounded in-memory ring buffer
 * ({@link #MAX_EVENTS}) and performs zero disk writes on passing runs.
 */
public final class RewindProfileRecorder {

    public static final String SCHEMA_VERSION = "rewind-tier1-events/v1";
    public static final int MAX_EVENTS = 2048;
    private static final int MAX_STACK_FRAMES = 24;
    private static final int MAX_EXCEPTION_DEPTH = 8;
    private static final long DEFAULT_SAMPLE_INTERVAL_MS = 250L;

    private static final Object STATE_LOCK = new Object();
    private static final Object RING_LOCK = new Object();
    private static final AtomicBoolean SHUTDOWN_HOOK_REGISTERED = new AtomicBoolean(false);
    private static final AtomicBoolean FAILED = new AtomicBoolean(false);
    private static final AtomicBoolean FLUSHED = new AtomicBoolean(false);
    private static final AtomicLong SEQ_GEN = new AtomicLong(0L);
    private static final AtomicLong DROPPED_EVENTS = new AtomicLong(0L);
    private static final EventEntry[] RING = new EventEntry[MAX_EVENTS];

    private static volatile boolean disabled = false;
    private static volatile boolean configured = false;
    private static volatile boolean enabled = false;
    private static volatile Path eventsOut = null;
    private static volatile String jfrMode = "auto";
    private static volatile long sampleIntervalMs = DEFAULT_SAMPLE_INTERVAL_MS;
    private static volatile long startNanos = System.nanoTime();

    private static volatile String failureTarget = null;
    private static volatile String failureMessage = null;
    private static volatile List<ExceptionEntry> exceptionChain = null;
    private static volatile List<SampledThreadEntry> sampledThreads = null;

    private static volatile Thread samplerThread = null;
    private static volatile boolean samplerStopRequested = false;
    private static volatile Object jfrRecording = null;
    private static volatile boolean jfrEnabled = false;
    private static volatile boolean uncaughtHandlerInstalled = false;
    private static volatile Thread.UncaughtExceptionHandler priorUncaughtHandler = null;

    private static volatile double latestSystemLoadAverage = -1.0;
    private static volatile long latestGcCount = 0L;
    private static volatile long latestGcTimeMs = 0L;

    private static final class EventEntry {
        final long seq;
        final long tsOffsetMs;
        final String tid;
        final String kind;
        final String detail;
        final String loc;

        EventEntry(long seq, long tsOffsetMs, String tid, String kind, String detail, String loc) {
            this.seq = seq;
            this.tsOffsetMs = tsOffsetMs;
            this.tid = tid;
            this.kind = kind;
            this.detail = detail;
            this.loc = loc;
        }
    }

    private static final class ExceptionEntry {
        final String type;
        final String message;
        final List<String> stack;

        ExceptionEntry(String type, String message, List<String> stack) {
            this.type = type;
            this.message = message;
            this.stack = stack;
        }
    }

    private static final class SampledThreadEntry {
        final String tid;
        final String name;
        final String state;
        final List<String> stack;

        SampledThreadEntry(String tid, String name, String state, List<String> stack) {
            this.tid = tid;
            this.name = name;
            this.state = state;
            this.stack = stack;
        }
    }

    private RewindProfileRecorder() {
    }

    public static void configure(Path out, String mode, long intervalMs) {
        synchronized (STATE_LOCK) {
            try {
                if (isKillSwitchOff()) {
                    disableInternal();
                    return;
                }
                disabled = false;
                eventsOut = out;
                jfrMode = (mode == null || isBlank(mode)) ? "auto" : mode.trim();
                if (intervalMs > 0L) {
                    sampleIntervalMs = intervalMs;
                } else {
                    sampleIntervalMs = parseLongOrDefault(
                            sysPropOrEnv("rewind.profile.sampleIntervalMs", "REWIND_PROFILE_SAMPLE_INTERVAL_MS"),
                            DEFAULT_SAMPLE_INTERVAL_MS
                    );
                }
                startNanos = System.nanoTime();
                configured = true;
            } catch (Throwable t) {
                disableInternal();
            }
        }
    }

    public static void start() {
        synchronized (STATE_LOCK) {
            try {
                if (isKillSwitchOff()) {
                    disableInternal();
                    return;
                }
                if (disabled || enabled) {
                    return;
                }
                if (!configured) {
                    configure(eventsOut, jfrMode, sampleIntervalMs);
                    if (disabled) {
                        return;
                    }
                }
                startNanos = System.nanoTime();
                enabled = true;
                registerShutdownHookOnce();
                installUncaughtHandler();
                installSignalHandlers();
                startJfrIfRequested();
                startSamplerThread();
                recordEvent("PROFILE_START", "tier=tier1,jfr=" + jfrEnabled, "RewindProfileRecorder");
            } catch (Throwable t) {
                disableInternal();
            }
        }
    }

    public static boolean isEnabled() {
        return enabled && !disabled;
    }

    public static boolean hasFailure() {
        return FAILED.get();
    }

    public static void markFailure(String target, Throwable cause) {
        if (!isEnabled()) {
            return;
        }
        try {
            boolean first = FAILED.compareAndSet(false, true);
            if (first || (failureTarget == null && target != null)) {
                failureTarget = target;
            }
            if (cause != null && (failureMessage == null || first)) {
                String msg = cause.getMessage();
                failureMessage = msg != null
                        ? cause.getClass().getName() + ": " + msg
                        : cause.getClass().getName();
            } else if (failureMessage == null && target != null) {
                failureMessage = target;
            }
            if (cause != null && exceptionChain == null) {
                exceptionChain = captureExceptionChain(cause);
            }
            if (sampledThreads == null) {
                sampledThreads = captureAllThreadStacks();
            }
            collectHostMetrics();
            String detail = cause != null ? cause.getClass().getName() : (target != null ? target : "failure");
            recordEvent("FAILURE", detail, firstStackLoc(cause));
        } catch (Throwable t) {
            disableInternal();
        }
    }

    public static void recordEvent(String kind, String detail, String loc) {
        if (!isEnabled()) {
            return;
        }
        try {
            String tid = "T" + Thread.currentThread().getId();
            String k = kind != null ? kind : "EVENT";
            synchronized (RING_LOCK) {
                if (disabled) {
                    return;
                }
                // A2:PROF-03: reserve the sequence number and publish the slot in the same critical
                // section. Taking the sequence before the lock let a thread that stalled between the
                // two overwrite a newer entry (seq + MAX_EVENTS) with its older one.
                long seq = SEQ_GEN.incrementAndGet();
                long offsetMs = Math.max(0L, (System.nanoTime() - startNanos) / 1_000_000L);
                EventEntry entry = new EventEntry(seq, offsetMs, tid, k, detail, loc);
                int slot = (int) ((seq - 1L) % MAX_EVENTS);
                if (RING[slot] != null) {
                    DROPPED_EVENTS.incrementAndGet();
                }
                RING[slot] = entry;
            }
        } catch (Throwable t) {
            disableInternal();
        }
    }

    public static void flushNow() {
        if (!FAILED.get() || disabled) {
            return;
        }
        Path out = eventsOut;
        if (out == null) {
            return;
        }
        try {
            if (!FLUSHED.compareAndSet(false, true)) {
                return;
            }
            String json = buildJsonReport();
            atomicWriteUtf8(out, json);
        } catch (Throwable t) {
            disableInternal();
        }
    }

    public static void resetForTests() {
        synchronized (STATE_LOCK) {
            stopSamplerThread();
            closeJfrQuietly();
            restoreUncaughtHandler();
            synchronized (RING_LOCK) {
                for (int i = 0; i < MAX_EVENTS; i++) {
                    RING[i] = null;
                }
            }
            SEQ_GEN.set(0L);
            DROPPED_EVENTS.set(0L);
            FAILED.set(false);
            FLUSHED.set(false);
            disabled = false;
            configured = false;
            enabled = false;
            eventsOut = null;
            jfrMode = "auto";
            sampleIntervalMs = DEFAULT_SAMPLE_INTERVAL_MS;
            startNanos = System.nanoTime();
            failureTarget = null;
            failureMessage = null;
            exceptionChain = null;
            sampledThreads = null;
            jfrEnabled = false;
            samplerStopRequested = false;
            latestSystemLoadAverage = -1.0;
            latestGcCount = 0L;
            latestGcTimeMs = 0L;
        }
    }

    private static void disableInternal() {
        disabled = true;
        enabled = false;
        stopSamplerThread();
        closeJfrQuietly();
        synchronized (RING_LOCK) {
            for (int i = 0; i < MAX_EVENTS; i++) {
                RING[i] = null;
            }
        }
        exceptionChain = null;
        sampledThreads = null;
    }

    private static void registerShutdownHookOnce() {
        if (SHUTDOWN_HOOK_REGISTERED.compareAndSet(false, true)) {
            try {
                Thread hook = new Thread(new Runnable() {
                    @Override
                    public void run() {
                        onShutdown();
                    }
                }, "rewind-profile-shutdown");
                Runtime.getRuntime().addShutdownHook(hook);
            } catch (Throwable ignored) {
                // Shutdown hook registration can fail if JVM is already shutting down.
            }
        }
    }

    private static void onShutdown() {
        try {
            stopSamplerThread();
            closeJfrQuietly();
            if (!FAILED.get() || disabled) {
                synchronized (RING_LOCK) {
                    for (int i = 0; i < MAX_EVENTS; i++) {
                        RING[i] = null;
                    }
                }
                exceptionChain = null;
                sampledThreads = null;
                return;
            }
            flushNow();
        } catch (Throwable t) {
            disableInternal();
        }
    }

    private static void installUncaughtHandler() {
        if (uncaughtHandlerInstalled) {
            return;
        }
        try {
            final Thread.UncaughtExceptionHandler prev = Thread.getDefaultUncaughtExceptionHandler();
            priorUncaughtHandler = prev;
            Thread.UncaughtExceptionHandler wrapper = new Thread.UncaughtExceptionHandler() {
                @Override
                public void uncaughtException(Thread t, Throwable e) {
                    if (isEnabled()) {
                        try {
                            String tName = t != null ? t.getName() : "unknown";
                            recordEvent(
                                    "UNCAUGHT_EXCEPTION",
                                    e != null ? (e.getClass().getName() + ": " + e.getMessage()) : "null",
                                    firstStackLoc(e)
                            );
                            markFailure("uncaught:" + tName, e);
                        } catch (Throwable ignored) {
                        }
                    }
                    if (prev != null) {
                        prev.uncaughtException(t, e);
                    } else {
                        String tName = t != null ? t.getName() : "unknown";
                        System.err.print("Exception in thread \"" + tName + "\" ");
                        if (e != null) {
                            e.printStackTrace(System.err);
                        } else {
                            System.err.println("null");
                        }
                    }
                }
            };
            Thread.setDefaultUncaughtExceptionHandler(wrapper);
            uncaughtHandlerInstalled = true;
        } catch (Throwable ignored) {
        }
    }

    private static void restoreUncaughtHandler() {
        if (uncaughtHandlerInstalled) {
            try {
                Thread.setDefaultUncaughtExceptionHandler(priorUncaughtHandler);
            } catch (Throwable ignored) {
            }
            priorUncaughtHandler = null;
            uncaughtHandlerInstalled = false;
        }
    }

    private static void installSignalHandlers() {
        try {
            final Class<?> sigCls = Class.forName("sun.misc.Signal");
            final Class<?> handlerCls = Class.forName("sun.misc.SignalHandler");
            final Object sigDfl = getStaticFieldQuietly(handlerCls, "SIG_DFL");
            final Object sigIgn = getStaticFieldQuietly(handlerCls, "SIG_IGN");
            final Method handleMethod = sigCls.getMethod("handle", sigCls, handlerCls);
            final Method sigHandleMethod = handlerCls.getMethod("handle", sigCls);
            final String[] signals = new String[]{"TERM", "INT"};
            for (final String sigName : signals) {
                try {
                    Object sig = sigCls.getConstructor(String.class).newInstance(sigName);
                    final Object[] prevHolder = new Object[1];
                    Object proxy = Proxy.newProxyInstance(
                            handlerCls.getClassLoader(),
                            new Class<?>[]{handlerCls},
                            new InvocationHandler() {
                                @Override
                                public Object invoke(Object proxyObj, Method method, Object[] args) throws Throwable {
                                    if ("handle".equals(method.getName()) && args != null && args.length == 1) {
                                        if (isEnabled()) {
                                            try {
                                                recordEvent("SIGNAL", "signal:SIG" + sigName, null);
                                                markFailure("signal:SIG" + sigName, null);
                                                flushNow();
                                            } catch (Throwable ignored) {
                                            }
                                        }
                                        Object prev = prevHolder[0];
                                        if (prev != null && prev != sigDfl && prev != sigIgn) {
                                            try {
                                                sigHandleMethod.invoke(prev, args[0]);
                                            } catch (Throwable ignored) {
                                            }
                                        }
                                        return null;
                                    }
                                    return null;
                                }
                            }
                    );
                    prevHolder[0] = handleMethod.invoke(null, sig, proxy);
                } catch (Throwable ignored) {
                }
            }
        } catch (Throwable ignored) {
        }
    }

    private static Object getStaticFieldQuietly(Class<?> cls, String field) {
        try {
            return cls.getField(field).get(null);
        } catch (Throwable ignored) {
            return null;
        }
    }

    private static void startJfrIfRequested() {
        if (!"true".equalsIgnoreCase(jfrMode) && !"on".equalsIgnoreCase(jfrMode)) {
            jfrEnabled = false;
            return;
        }
        try {
            Class<?> recCls = Class.forName("jdk.jfr.Recording");
            Object rec = recCls.getConstructor().newInstance();
            recCls.getMethod("setName", String.class).invoke(rec, "rewind-tier1");
            recCls.getMethod("setToDisk", boolean.class).invoke(rec, Boolean.FALSE);

            Method enableMethod = recCls.getMethod("enable", String.class);
            String[] thresholdEvents = new String[]{
                    "jdk.JavaMonitorEnter",
                    "jdk.ThreadPark",
                    "jdk.SocketRead",
                    "jdk.SocketWrite",
                    "jdk.FileRead",
                    "jdk.FileWrite"
            };
            Duration threshold = Duration.ofMillis(10L);
            for (String ev : thresholdEvents) {
                try {
                    Object settings = enableMethod.invoke(rec, ev);
                    if (settings != null) {
                        Method withThreshold = settings.getClass().getMethod("withThreshold", Duration.class);
                        withThreshold.invoke(settings, threshold);
                    }
                } catch (Throwable ignored) {
                }
            }
            String[] noThresholdEvents = new String[]{
                    "jdk.ThreadStart",
                    "jdk.ThreadEnd",
                    "jdk.GarbageCollection"
            };
            for (String ev : noThresholdEvents) {
                try {
                    enableMethod.invoke(rec, ev);
                } catch (Throwable ignored) {
                }
            }
            try {
                Object cpuSettings = enableMethod.invoke(rec, "jdk.CPULoad");
                if (cpuSettings != null) {
                    Method withPeriod = cpuSettings.getClass().getMethod("withPeriod", Duration.class);
                    withPeriod.invoke(cpuSettings, Duration.ofMillis(Math.max(200L, sampleIntervalMs)));
                }
            } catch (Throwable ignored) {
            }

            recCls.getMethod("start").invoke(rec);
            jfrRecording = rec;
            jfrEnabled = true;
        } catch (Throwable ignored) {
            jfrRecording = null;
            jfrEnabled = false;
        }
    }

    private static void closeJfrQuietly() {
        Object rec = jfrRecording;
        jfrRecording = null;
        if (rec != null) {
            try {
                rec.getClass().getMethod("close").invoke(rec);
            } catch (Throwable ignored) {
            }
        }
    }

    private static void startSamplerThread() {
        if (samplerThread != null) {
            return;
        }
        samplerStopRequested = false;
        final long interval = Math.max(20L, sampleIntervalMs);
        Thread t = new Thread(new Runnable() {
            @Override
            public void run() {
                while (isEnabled() && !samplerStopRequested && !Thread.currentThread().isInterrupted()) {
                    try {
                        Thread.sleep(interval);
                    } catch (InterruptedException ie) {
                        Thread.currentThread().interrupt();
                        break;
                    }
                    if (!isEnabled() || samplerStopRequested) {
                        break;
                    }
                    try {
                        sampleTick();
                    } catch (Throwable ignored) {
                        break;
                    }
                }
            }
        }, "rewind-profile-sampler");
        t.setDaemon(true);
        samplerThread = t;
        t.start();
    }

    private static void stopSamplerThread() {
        samplerStopRequested = true;
        Thread t = samplerThread;
        samplerThread = null;
        if (t != null) {
            t.interrupt();
            try {
                t.join(20L);
            } catch (InterruptedException ignored) {
                Thread.currentThread().interrupt();
            }
        }
    }

    private static void sampleTick() {
        collectHostMetrics();
        try {
            Class<?> mfCls = Class.forName("java.lang.management.ManagementFactory");
            Object threadBean = mfCls.getMethod("getThreadMXBean").invoke(null);
            if (threadBean != null) {
                Object countObj = threadBean.getClass().getMethod("getThreadCount").invoke(threadBean);
                if (countObj instanceof Number) {
                    recordEvent(
                            "SAMPLE",
                            "threads=" + ((Number) countObj).intValue()
                                    + ",gcCount=" + latestGcCount
                                    + ",gcTimeMs=" + latestGcTimeMs,
                            null
                    );
                }
            }
        } catch (Throwable ignored) {
        }
    }

    private static void collectHostMetrics() {
        try {
            Class<?> mfCls = Class.forName("java.lang.management.ManagementFactory");
            Object osBean = mfCls.getMethod("getOperatingSystemMXBean").invoke(null);
            if (osBean != null) {
                Object loadObj = osBean.getClass().getMethod("getSystemLoadAverage").invoke(osBean);
                if (loadObj instanceof Number) {
                    latestSystemLoadAverage = ((Number) loadObj).doubleValue();
                }
            }
            Object gcBeansObj = mfCls.getMethod("getGarbageCollectorMXBeans").invoke(null);
            if (gcBeansObj instanceof List<?>) {
                long totalCount = 0L;
                long totalTime = 0L;
                for (Object gc : (List<?>) gcBeansObj) {
                    if (gc == null) {
                        continue;
                    }
                    Object c = gc.getClass().getMethod("getCollectionCount").invoke(gc);
                    Object tm = gc.getClass().getMethod("getCollectionTime").invoke(gc);
                    if (c instanceof Number && ((Number) c).longValue() > 0L) {
                        totalCount += ((Number) c).longValue();
                    }
                    if (tm instanceof Number && ((Number) tm).longValue() > 0L) {
                        totalTime += ((Number) tm).longValue();
                    }
                }
                latestGcCount = totalCount;
                latestGcTimeMs = totalTime;
            }
        } catch (Throwable ignored) {
        }
    }

    private static List<ExceptionEntry> captureExceptionChain(Throwable root) {
        List<ExceptionEntry> chain = new ArrayList<>();
        Throwable cur = root;
        int depth = 0;
        while (cur != null && depth < MAX_EXCEPTION_DEPTH) {
            StackTraceElement[] st = cur.getStackTrace();
            List<String> frames = new ArrayList<>();
            if (st != null) {
                int lim = Math.min(st.length, MAX_STACK_FRAMES);
                for (int i = 0; i < lim; i++) {
                    frames.add(String.valueOf(st[i]));
                }
            }
            chain.add(new ExceptionEntry(cur.getClass().getName(), cur.getMessage(), frames));
            Throwable next = cur.getCause();
            if (next == cur) {
                break;
            }
            cur = next;
            depth++;
        }
        return chain;
    }

    private static List<SampledThreadEntry> captureAllThreadStacks() {
        List<SampledThreadEntry> list = new ArrayList<>();
        try {
            Class<?> mfCls = Class.forName("java.lang.management.ManagementFactory");
            Object threadBean = mfCls.getMethod("getThreadMXBean").invoke(null);
            if (threadBean != null) {
                Object infosObj = threadBean.getClass()
                        .getMethod("dumpAllThreads", boolean.class, boolean.class)
                        .invoke(threadBean, Boolean.FALSE, Boolean.FALSE);
                if (infosObj != null && infosObj.getClass().isArray()) {
                    int len = Array.getLength(infosObj);
                    for (int i = 0; i < len; i++) {
                        Object info = Array.get(infosObj, i);
                        if (info == null) {
                            continue;
                        }
                        Class<?> infoCls = info.getClass();
                        long tid = ((Number) infoCls.getMethod("getThreadId").invoke(info)).longValue();
                        String name = String.valueOf(infoCls.getMethod("getThreadName").invoke(info));
                        String state = String.valueOf(infoCls.getMethod("getThreadState").invoke(info));
                        StackTraceElement[] st = (StackTraceElement[]) infoCls.getMethod("getStackTrace").invoke(info);
                        list.add(new SampledThreadEntry("T" + tid, name, state, boundFrames(st)));
                    }
                    return list;
                }
            }
        } catch (Throwable ignored) {
        }
        try {
            Map<Thread, StackTraceElement[]> traces = Thread.getAllStackTraces();
            for (Map.Entry<Thread, StackTraceElement[]> e : traces.entrySet()) {
                Thread t = e.getKey();
                if (t == null) {
                    continue;
                }
                list.add(new SampledThreadEntry(
                        "T" + t.getId(),
                        t.getName(),
                        t.getState().name(),
                        boundFrames(e.getValue())
                ));
            }
        } catch (Throwable ignored) {
        }
        return list;
    }

    private static List<String> boundFrames(StackTraceElement[] st) {
        List<String> frames = new ArrayList<>();
        if (st != null) {
            int lim = Math.min(st.length, MAX_STACK_FRAMES);
            for (int i = 0; i < lim; i++) {
                frames.add(String.valueOf(st[i]));
            }
        }
        return frames;
    }

    private static String firstStackLoc(Throwable t) {
        if (t == null) {
            return null;
        }
        StackTraceElement[] st = t.getStackTrace();
        if (st == null || st.length == 0) {
            return null;
        }
        for (StackTraceElement el : st) {
            if (el != null && !el.getClassName().startsWith("dev.rewind.")) {
                String fn = el.getFileName();
                int ln = el.getLineNumber();
                return fn != null && ln > 0 ? (fn + ":" + ln) : (el.getClassName() + "." + el.getMethodName());
            }
        }
        StackTraceElement top = st[0];
        if (top == null) {
            return null;
        }
        String fn = top.getFileName();
        int ln = top.getLineNumber();
        return fn != null && ln > 0 ? (fn + ":" + ln) : (top.getClassName() + "." + top.getMethodName());
    }

    private static String buildJsonReport() {
        collectHostMetrics();
        List<EventEntry> snapshot = new ArrayList<>();
        synchronized (RING_LOCK) {
            for (EventEntry e : RING) {
                if (e != null) {
                    snapshot.add(e);
                }
            }
        }
        java.util.Collections.sort(snapshot, new java.util.Comparator<EventEntry>() {
            @Override
            public int compare(EventEntry a, EventEntry b) {
                return Long.compare(a.seq, b.seq);
            }
        });

        StringBuilder sb = new StringBuilder(4096);
        sb.append("{\n");
        sb.append("  \"schemaVersion\": ");
        appendJsonString(sb, SCHEMA_VERSION);
        sb.append(",\n  \"createdAt\": ");
        appendJsonString(sb, Instant.now().toString());
        sb.append(",\n  \"target\": ");
        appendJsonString(sb, failureTarget);
        sb.append(",\n  \"failureMessage\": ");
        appendJsonString(sb, failureMessage);

        sb.append(",\n  \"exceptionChain\": [");
        List<ExceptionEntry> chain = exceptionChain;
        if (chain != null && !chain.isEmpty()) {
            for (int i = 0; i < chain.size(); i++) {
                if (i > 0) sb.append(',');
                ExceptionEntry ex = chain.get(i);
                sb.append("\n    {\"type\": ");
                appendJsonString(sb, ex.type);
                sb.append(", \"message\": ");
                appendJsonString(sb, ex.message);
                sb.append(", \"stack\": [");
                for (int j = 0; j < ex.stack.size(); j++) {
                    if (j > 0) sb.append(", ");
                    appendJsonString(sb, ex.stack.get(j));
                }
                sb.append("]}");
            }
            sb.append("\n  ");
        }
        sb.append("]");

        sb.append(",\n  \"droppedEvents\": ").append(DROPPED_EVENTS.get());
        sb.append(",\n  \"jfrEnabled\": ").append(jfrEnabled);

        sb.append(",\n  \"host\": {");
        sb.append("\"jvmVersion\": ");
        appendJsonString(sb, System.getProperty("java.version", "unknown"));
        sb.append(", \"availableProcessors\": ").append(Runtime.getRuntime().availableProcessors());
        sb.append(", \"systemLoadAverage\": ").append(latestSystemLoadAverage);
        sb.append(", \"gcCount\": ").append(latestGcCount);
        sb.append(", \"gcTimeMs\": ").append(latestGcTimeMs);
        sb.append("}");

        sb.append(",\n  \"events\": [");
        for (int i = 0; i < snapshot.size(); i++) {
            if (i > 0) sb.append(',');
            EventEntry ev = snapshot.get(i);
            sb.append("\n    {\"seq\": ").append(ev.seq);
            sb.append(", \"tsOffsetMs\": ").append(ev.tsOffsetMs);
            sb.append(", \"tid\": ");
            appendJsonString(sb, ev.tid);
            sb.append(", \"kind\": ");
            appendJsonString(sb, ev.kind);
            sb.append(", \"detail\": ");
            appendJsonString(sb, ev.detail);
            sb.append(", \"loc\": ");
            appendJsonString(sb, ev.loc);
            sb.append('}');
        }
        if (!snapshot.isEmpty()) {
            sb.append("\n  ");
        }
        sb.append(']');

        sb.append(",\n  \"sampledThreads\": [");
        List<SampledThreadEntry> threads = sampledThreads;
        if (threads != null && !threads.isEmpty()) {
            for (int i = 0; i < threads.size(); i++) {
                if (i > 0) sb.append(',');
                SampledThreadEntry st = threads.get(i);
                sb.append("\n    {\"tid\": ");
                appendJsonString(sb, st.tid);
                sb.append(", \"name\": ");
                appendJsonString(sb, st.name);
                sb.append(", \"state\": ");
                appendJsonString(sb, st.state);
                sb.append(", \"stack\": [");
                for (int j = 0; j < st.stack.size(); j++) {
                    if (j > 0) sb.append(", ");
                    appendJsonString(sb, st.stack.get(j));
                }
                sb.append("]}");
            }
            sb.append("\n  ");
        }
        sb.append("]\n}\n");
        return sb.toString();
    }

    static boolean isKillSwitchOff() {
        return "off".equalsIgnoreCase(sysPropOrEnv("rewind.profile", "REWIND_PROFILE"));
    }

    static String sysPropOrEnv(String propKey, String envKey) {
        String p = System.getProperty(propKey);
        if (p != null) {
            return p.trim();
        }
        String e = System.getenv(envKey);
        return e != null ? e.trim() : null;
    }

    static long parseLongOrDefault(String raw, long defVal) {
        if (isBlank(raw)) {
            return defVal;
        }
        try {
            long v = Long.parseLong(raw.trim());
            return v > 0L ? v : defVal;
        } catch (NumberFormatException ignored) {
            return defVal;
        }
    }

    static boolean isBlank(String s) {
        if (s == null || s.isEmpty()) {
            return true;
        }
        for (int i = 0; i < s.length(); i++) {
            if (!Character.isWhitespace(s.charAt(i))) {
                return false;
            }
        }
        return true;
    }

    static void appendJsonString(StringBuilder sb, String s) {
        if (s == null) {
            sb.append("null");
            return;
        }
        sb.append('"');
        for (int i = 0; i < s.length(); i++) {
            char c = s.charAt(i);
            switch (c) {
                case '"':
                    sb.append("\\\"");
                    break;
                case '\\':
                    sb.append("\\\\");
                    break;
                case '\b':
                    sb.append("\\b");
                    break;
                case '\f':
                    sb.append("\\f");
                    break;
                case '\n':
                    sb.append("\\n");
                    break;
                case '\r':
                    sb.append("\\r");
                    break;
                case '\t':
                    sb.append("\\t");
                    break;
                default:
                    if (c < 0x20) {
                        sb.append(String.format("\\u%04x", (int) c));
                    } else {
                        sb.append(c);
                    }
                    break;
            }
        }
        sb.append('"');
    }

    static void atomicWriteUtf8(Path out, String content) throws IOException {
        Path absOut = out.toAbsolutePath();
        Path parent = absOut.getParent();
        if (parent != null) {
            Files.createDirectories(parent);
        }
        String name = absOut.getFileName().toString();
        Path tmp = Files.createTempFile(parent != null ? parent : Paths.get("."), "." + name + ".", ".tmp");
        try {
            try (BufferedWriter writer = Files.newBufferedWriter(tmp, StandardCharsets.UTF_8)) {
                writer.write(content);
            }
            try {
                Files.move(tmp, absOut, StandardCopyOption.ATOMIC_MOVE, StandardCopyOption.REPLACE_EXISTING);
            } catch (AtomicMoveNotSupportedException ignored) {
                Files.move(tmp, absOut, StandardCopyOption.REPLACE_EXISTING);
            }
        } finally {
            Files.deleteIfExists(tmp);
        }
    }
}
