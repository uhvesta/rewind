package dev.rewind.agent;

import dev.rewind.rt.RewindCapsuleV2Recorder;
import dev.rewind.rt.RewindScheduler;

import java.lang.annotation.Annotation;
import java.lang.reflect.Array;
import java.lang.reflect.InvocationHandler;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.lang.reflect.Proxy;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.HashSet;
import java.util.Iterator;
import java.util.List;
import java.util.ServiceLoader;
import java.util.Set;
import java.util.concurrent.atomic.AtomicReference;

/**
 * Reflective runner for {@code sbt.testing.Framework} implementations (ScalaTest, MUnit,
 * Weaver-test, ZIO Test, uTest) with zero compile-time dependency on {@code sbt-test-interface}.
 */
public final class SbtFrameworkInvoker {

    private static final List<String> WELL_KNOWN_FRAMEWORKS = Collections.unmodifiableList(Arrays.asList(
            "org.scalatest.tools.Framework",
            "munit.Framework",
            "weaver.framework.CatsEffect",
            "zio.test.sbt.ZTestFramework",
            "utest.runner.Framework"
    ));

    private SbtFrameworkInvoker() {
    }

    public static boolean isSbtTestingAvailable(ClassLoader loader) {
        return resolveSbtClass("sbt.testing.Framework", loader, null) != null;
    }

    public static boolean tryRun(Class<?> testClass, String methodName) throws Throwable {
        if (testClass == null) {
            return false;
        }
        ClassLoader loader = testClass.getClassLoader() != null
                ? testClass.getClassLoader()
                : SbtFrameworkInvoker.class.getClassLoader();
        Class<?> frameworkClass = resolveSbtClass("sbt.testing.Framework", loader, null);
        if (frameworkClass == null) {
            return false;
        }

        List<Object> discovered = new ArrayList<Object>();
        Set<String> seenClasses = new HashSet<String>();
        try {
            ServiceLoader<?> sl = ServiceLoader.load(frameworkClass, loader);
            Iterator<?> it = sl.iterator();
            while (it.hasNext()) {
                try {
                    Object fw = it.next();
                    if (fw != null && seenClasses.add(fw.getClass().getName())) {
                        discovered.add(fw);
                    }
                } catch (Throwable ignored) {
                }
            }
        } catch (Throwable ignored) {
        }

        for (String clsName : WELL_KNOWN_FRAMEWORKS) {
            if (seenClasses.contains(clsName)) {
                continue;
            }
            try {
                Class<?> fwCls = Class.forName(clsName, true, loader);
                if (frameworkClass.isAssignableFrom(fwCls)) {
                    Object fw = fwCls.getDeclaredConstructor().newInstance();
                    discovered.add(fw);
                    seenClasses.add(clsName);
                }
            } catch (Throwable ignored) {
            }
        }
        return tryRun(testClass, methodName, discovered);
    }

    public static boolean tryRun(Class<?> testClass, String methodName, List<?> frameworks)
            throws Throwable {
        if (testClass == null || frameworks == null || frameworks.isEmpty()) {
            return false;
        }
        ClassLoader primary = testClass.getClassLoader();
        ClassLoader secondary = null;
        for (Object fw : frameworks) {
            if (fw != null) {
                secondary = fw.getClass().getClassLoader();
                if (secondary != null) {
                    break;
                }
            }
        }

        Class<?> frameworkCls = resolveSbtClass("sbt.testing.Framework", primary, secondary);
        Class<?> fingerprintCls = resolveSbtClass("sbt.testing.Fingerprint", primary, secondary);
        Class<?> subclassFpCls = resolveSbtClass("sbt.testing.SubclassFingerprint", primary, secondary);
        Class<?> annotatedFpCls = resolveSbtClass("sbt.testing.AnnotatedFingerprint", primary, secondary);
        Class<?> runnerCls = resolveSbtClass("sbt.testing.Runner", primary, secondary);
        Class<?> taskDefCls = resolveSbtClass("sbt.testing.TaskDef", primary, secondary);
        Class<?> selectorCls = resolveSbtClass("sbt.testing.Selector", primary, secondary);
        Class<?> suiteSelectorCls = resolveSbtClass("sbt.testing.SuiteSelector", primary, secondary);
        Class<?> testSelectorCls = resolveSbtClass("sbt.testing.TestSelector", primary, secondary);
        Class<?> taskCls = resolveSbtClass("sbt.testing.Task", primary, secondary);
        Class<?> eventHandlerCls = resolveSbtClass("sbt.testing.EventHandler", primary, secondary);
        Class<?> eventCls = resolveSbtClass("sbt.testing.Event", primary, secondary);
        Class<?> loggerCls = resolveSbtClass("sbt.testing.Logger", primary, secondary);
        Class<?> optThrowableCls = resolveSbtClass("sbt.testing.OptionalThrowable", primary, secondary);

        if (frameworkCls == null || fingerprintCls == null || runnerCls == null
                || taskDefCls == null || selectorCls == null || suiteSelectorCls == null
                || testSelectorCls == null || taskCls == null || eventHandlerCls == null
                || eventCls == null || loggerCls == null || optThrowableCls == null) {
            return false;
        }

        Method fingerprintsMethod = frameworkCls.getMethod("fingerprints");
        Method runnerMethod = frameworkCls.getMethod(
                "runner", String[].class, String[].class, ClassLoader.class);
        Method tasksMethod = runnerCls.getMethod(
                "tasks", Array.newInstance(taskDefCls, 0).getClass());
        Method doneMethod = runnerCls.getMethod("done");
        Method executeMethod = taskCls.getMethod(
                "execute", eventHandlerCls, Array.newInstance(loggerCls, 0).getClass());

        Object matchedFramework = null;
        Object matchedFingerprint = null;
        for (Object fw : frameworks) {
            if (fw == null || !frameworkCls.isInstance(fw)) {
                continue;
            }
            Object[] fps = (Object[]) fingerprintsMethod.invoke(fw);
            if (fps == null) {
                continue;
            }
            for (Object fp : fps) {
                if (fp != null && matchesFingerprint(testClass, fp, subclassFpCls, annotatedFpCls)) {
                    matchedFramework = fw;
                    matchedFingerprint = fp;
                    break;
                }
            }
            if (matchedFramework != null) {
                break;
            }
        }
        if (matchedFramework == null) {
            return false;
        }

        Object selector = (methodName != null && !methodName.isEmpty())
                ? testSelectorCls.getConstructor(String.class).newInstance(methodName)
                : suiteSelectorCls.getDeclaredConstructor().newInstance();
        Object selectorsArr = Array.newInstance(selectorCls, 1);
        Array.set(selectorsArr, 0, selector);

        Object taskDef = taskDefCls
                .getConstructor(String.class, fingerprintCls, boolean.class, selectorsArr.getClass())
                .newInstance(testClass.getName(), matchedFingerprint, Boolean.TRUE, selectorsArr);
        Object taskDefsArr = Array.newInstance(taskDefCls, 1);
        Array.set(taskDefsArr, 0, taskDef);

        ClassLoader runLoader = primary != null ? primary : secondary;
        Object runner = runnerMethod.invoke(matchedFramework, new String[0], new String[0], runLoader);
        Object[] initialTasks = (Object[]) tasksMethod.invoke(runner, new Object[]{taskDefsArr});

        final String testId = (methodName != null && !methodName.isEmpty())
                ? (testClass.getName() + "#" + methodName)
                : testClass.getName();
        final AtomicReference<Throwable> firstFailure = new AtomicReference<Throwable>();
        final Method statusMethod = eventCls.getMethod("status");
        final Method throwableMethod = eventCls.getMethod("throwable");
        final Method isDefinedMethod = optThrowableCls.getMethod("isDefined");
        final Method getThrowableMethod = optThrowableCls.getMethod("get");

        ClassLoader proxyLoader = eventHandlerCls.getClassLoader() != null
                ? eventHandlerCls.getClassLoader()
                : runLoader;
        Object eventHandlerProxy = Proxy.newProxyInstance(
                proxyLoader,
                new Class<?>[]{eventHandlerCls},
                new InvocationHandler() {
                    @Override
                    public Object invoke(Object proxy, Method method, Object[] args) throws Throwable {
                        if (Object.class.equals(method.getDeclaringClass())) {
                            return handleObjectMethod(proxy, method, args, "SbtEventHandlerProxy");
                        }
                        if ("handle".equals(method.getName()) && args != null && args.length == 1 && args[0] != null) {
                            Object event = args[0];
                            Object status = statusMethod.invoke(event);
                            String statusName = (status instanceof Enum<?>)
                                    ? ((Enum<?>) status).name()
                                    : String.valueOf(status);
                            if ("Success".equals(statusName) || "Failure".equals(statusName)
                                    || "Error".equals(statusName)) {
                                TestRunCounts.executed();
                            } else {
                                TestRunCounts.skipped();
                            }
                            if ("Failure".equals(statusName) || "Error".equals(statusName)) {
                                Throwable failure = null;
                                Object opt = throwableMethod.invoke(event);
                                if (opt != null && Boolean.TRUE.equals(isDefinedMethod.invoke(opt))) {
                                    Object t = getThrowableMethod.invoke(opt);
                                    if (t instanceof Throwable) {
                                        failure = (Throwable) t;
                                    }
                                }
                                if (failure == null) {
                                    failure = new AssertionError(
                                            "sbt test failed: " + testId + " (status=" + statusName + ")");
                                }
                                firstFailure.compareAndSet(null, failure);
                                if (RewindCapsuleV2Recorder.isEnabled()) {
                                    RewindCapsuleV2Recorder.freezeOnFailure(testId, failure, true);
                                }
                            }
                        }
                        return null;
                    }
                });

        Object loggerProxy = Proxy.newProxyInstance(
                proxyLoader,
                new Class<?>[]{loggerCls},
                new InvocationHandler() {
                    @Override
                    public Object invoke(Object proxy, Method method, Object[] args) {
                        if (Object.class.equals(method.getDeclaringClass())) {
                            return handleObjectMethod(proxy, method, args, "SbtLoggerProxy");
                        }
                        String mName = method.getName();
                        if ("ansiCodesSupported".equals(mName)) {
                            return Boolean.FALSE;
                        }
                        if ("error".equals(mName) && args != null && args.length == 1) {
                            System.err.println("[sbt-error] " + args[0]);
                        }
                        return null;
                    }
                });
        Object loggersArr = Array.newInstance(loggerCls, 1);
        Array.set(loggersArr, 0, loggerProxy);

        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.setCurrentTestId(testId);
        }
        boolean startedHere = sched != null && sched.markTargetStart(testId, "sbt");
        boolean ok = false;
        try {
            ArrayDeque<Object> queue = new ArrayDeque<Object>();
            if (initialTasks != null) {
                for (Object t : initialTasks) {
                    if (t != null) {
                        queue.add(t);
                    }
                }
            }
            while (!queue.isEmpty()) {
                Object task = queue.poll();
                Object[] nested = (Object[]) executeMethod.invoke(task, eventHandlerProxy, loggersArr);
                if (nested != null) {
                    for (Object nt : nested) {
                        if (nt != null) {
                            queue.add(nt);
                        }
                    }
                }
            }
            Throwable failure = firstFailure.get();
            if (failure != null) {
                if (sched != null && RewindScheduler.isAssertionThrowable(failure)) {
                    sched.markAssertionEntry(testId, failure);
                }
                throw failure;
            }
            if (sched != null) {
                sched.markAssertionEntry(testId, null);
            }
            if (RewindCapsuleV2Recorder.isEnabled()) {
                RewindCapsuleV2Recorder.resetOnPass();
            }
            ok = true;
            return true;
        } catch (InvocationTargetException ite) {
            Throwable unwrapped = ite.getCause() != null ? ite.getCause() : ite;
            if (sched != null && RewindScheduler.isAssertionThrowable(unwrapped)) {
                sched.markAssertionEntry(testId, unwrapped);
            }
            if (RewindCapsuleV2Recorder.isEnabled()) {
                RewindCapsuleV2Recorder.freezeOnFailure(testId, unwrapped, true);
            }
            throw unwrapped;
        } finally {
            try {
                doneMethod.invoke(runner);
            } catch (Throwable ignored) {
            }
            if (startedHere) {
                sched.markTargetEnd(testId, ok);
            }
        }
    }

    private static Class<?> resolveSbtClass(String name, ClassLoader primary, ClassLoader secondary) {
        ClassLoader[] loaders = new ClassLoader[]{
                primary,
                secondary,
                SbtFrameworkInvoker.class.getClassLoader()
        };
        for (ClassLoader cl : loaders) {
            if (cl == null) {
                continue;
            }
            try {
                return Class.forName(name, false, cl);
            } catch (ClassNotFoundException | NoClassDefFoundError ignored) {
            }
        }
        return null;
    }

    private static boolean matchesFingerprint(
            Class<?> testClass,
            Object fp,
            Class<?> subclassFpCls,
            Class<?> annotatedFpCls
    ) {
        try {
            if (subclassFpCls != null && subclassFpCls.isInstance(fp)) {
                Method isModuleMethod = subclassFpCls.getMethod("isModule");
                boolean isModule = Boolean.TRUE.equals(isModuleMethod.invoke(fp));
                if (isModule != testClass.getName().endsWith("$")) {
                    return false;
                }
                String superName = (String) subclassFpCls.getMethod("superclassName").invoke(fp);
                return superName != null && hasTypeInHierarchy(testClass, superName);
            }
            if (annotatedFpCls != null && annotatedFpCls.isInstance(fp)) {
                String annName = (String) annotatedFpCls.getMethod("annotationName").invoke(fp);
                return annName != null && hasAnnotation(testClass, annName);
            }
        } catch (Throwable ignored) {
        }
        return false;
    }

    private static boolean hasTypeInHierarchy(Class<?> clazz, String targetName) {
        ArrayDeque<Class<?>> queue = new ArrayDeque<Class<?>>();
        Set<Class<?>> visited = new HashSet<Class<?>>();
        queue.add(clazz);
        visited.add(clazz);
        while (!queue.isEmpty()) {
            Class<?> cur = queue.poll();
            if (targetName.equals(cur.getName())) {
                return true;
            }
            Class<?> sup = cur.getSuperclass();
            if (sup != null && visited.add(sup)) {
                queue.add(sup);
            }
            for (Class<?> iface : cur.getInterfaces()) {
                if (iface != null && visited.add(iface)) {
                    queue.add(iface);
                }
            }
        }
        return false;
    }

    private static boolean hasAnnotation(Class<?> clazz, String annotationName) {
        for (Annotation ann : clazz.getAnnotations()) {
            if (annotationName.equals(ann.annotationType().getName())) {
                return true;
            }
        }
        for (Method m : clazz.getDeclaredMethods()) {
            for (Annotation ann : m.getAnnotations()) {
                if (annotationName.equals(ann.annotationType().getName())) {
                    return true;
                }
            }
        }
        return false;
    }

    private static Object handleObjectMethod(
            Object proxy, Method method, Object[] args, String label) {
        String name = method.getName();
        if ("toString".equals(name)) {
            return label;
        }
        if ("hashCode".equals(name)) {
            return Integer.valueOf(System.identityHashCode(proxy));
        }
        if ("equals".equals(name)) {
            return Boolean.valueOf(args != null && args.length == 1 && proxy == args[0]);
        }
        return null;
    }
}
