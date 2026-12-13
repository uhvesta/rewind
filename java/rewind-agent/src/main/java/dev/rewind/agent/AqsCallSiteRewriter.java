package dev.rewind.agent;

import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassVisitor;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;

/**
 * F-JVMSEM-09 (A1:BC-09): call sites of the final {@code AbstractQueuedSynchronizer} /
 * {@code AbstractQueuedLongSynchronizer} entry points ({@code acquire*}, {@code tryAcquire*Nanos},
 * {@code release*}) and of the queue queries the runtime models ({@code hasQueuedThreads},
 * {@code hasQueuedPredecessors}, {@code getQueueLength}), on receivers whose static type is a synchronizer,
 * become static calls on {@code dev.rewind.rt.RewindAqsHooks} with the same name. The receiver is passed as
 * {@code Object} (the verifier loads no extra type); entry points also get {@code (String file, int line)}.
 *
 * <p>The methods are final in the JDK classes, so a matching name and descriptor on a synchronizer owner always
 * resolves to the JDK method. An owner whose hierarchy cannot be read is left unchanged.
 */
final class AqsCallSiteRewriter {

    static final String HOOKS = "dev/rewind/rt/RewindAqsHooks";
    static final String AQS = "java/util/concurrent/locks/AbstractQueuedSynchronizer";
    static final String AQLS = "java/util/concurrent/locks/AbstractQueuedLongSynchronizer";

    private static final int KIND_NONE = 0;
    private static final int KIND_INT = 1;
    private static final int KIND_LONG = 2;

    private static final String LOCATION_SUFFIX = "Ljava/lang/String;I)";

    private AqsCallSiteRewriter() {
    }

    /**
     * The hook descriptor for an {@code INVOKEVIRTUAL owner.name desc} that must be rewritten (hook name = {@code name}),
     * or null. A call to a queue query the runtime does not model records a coverage gap for {@code className}.
     */
    static String hookDescriptor(ClassLoader loader, String className, String owner, String name, String desc) {
        int argKind = entryPointArgKind(name, desc);
        if (argKind != KIND_NONE) {
            if (ownerKind(loader, owner) != argKind) {
                return null;
            }
            int close = desc.indexOf(')');
            return "(Ljava/lang/Object;" + desc.substring(1, close) + LOCATION_SUFFIX + desc.substring(close + 1);
        }
        if (isModelledQuery(name, desc)) {
            return ownerKind(loader, owner) != KIND_NONE ? "(Ljava/lang/Object;)" + desc.substring(2) : null;
        }
        if (isUnmodelledQuery(name) && ownerKind(loader, owner) != KIND_NONE) {
            dev.rewind.rt.RewindInstrumentationCoverage.record(
                    className, dev.rewind.rt.RewindInstrumentationCoverage.KIND_DEGRADED,
                    "aqs_queue_introspection_not_modelled: " + simpleName(owner) + "." + name
                            + " sees only the real AQS queue, not threads waiting under the scheduler",
                    null);
        }
        return null;
    }

    /** True when the hook descriptor ends in {@code (String file, int line)}: push them before the call. */
    static boolean takesLocation(String hookDesc) {
        return hookDesc.contains(LOCATION_SUFFIX);
    }

    /**
     * For a synchronizer subclass: records {@code aqs_condition_not_modelled} when it creates an AQS
     * {@code ConditionObject} (await/signal park inside the JDK, outside the scheduler).
     */
    static void recordConditionGap(ClassReader cr, String codeSource) {
        final String className = cr.getClassName();
        final boolean[] createsCondition = new boolean[1];
        cr.accept(new ClassVisitor(Opcodes.ASM9) {
            @Override
            public MethodVisitor visitMethod(
                    int access, String name, String descriptor, String signature, String[] exceptions) {
                return new MethodVisitor(Opcodes.ASM9) {
                    @Override
                    public void visitTypeInsn(int opcode, String type) {
                        if (opcode == Opcodes.NEW && isConditionObject(type)) {
                            createsCondition[0] = true;
                        }
                    }
                };
            }
        }, ClassReader.SKIP_DEBUG | ClassReader.SKIP_FRAMES);
        if (createsCondition[0]) {
            dev.rewind.rt.RewindInstrumentationCoverage.record(
                    className, dev.rewind.rt.RewindInstrumentationCoverage.KIND_DEGRADED,
                    "aqs_condition_not_modelled: creates an AbstractQueuedSynchronizer ConditionObject; await/signal"
                            + " park inside the JDK, outside the scheduler (reported as unmanaged blocking)",
                    codeSource);
        }
    }

    static boolean isConditionObject(String type) {
        return (AQS + "$ConditionObject").equals(type) || (AQLS + "$ConditionObject").equals(type);
    }

    /** KIND_INT / KIND_LONG when name+desc is a final AQS / AQLS acquire or release entry point. */
    static int entryPointArgKind(String name, String desc) {
        switch (name) {
            case "acquire":
            case "acquireInterruptibly":
            case "acquireShared":
            case "acquireSharedInterruptibly":
                return "(I)V".equals(desc) ? KIND_INT : "(J)V".equals(desc) ? KIND_LONG : KIND_NONE;
            case "tryAcquireNanos":
            case "tryAcquireSharedNanos":
                return "(IJ)Z".equals(desc) ? KIND_INT : "(JJ)Z".equals(desc) ? KIND_LONG : KIND_NONE;
            case "release":
            case "releaseShared":
                return "(I)Z".equals(desc) ? KIND_INT : "(J)Z".equals(desc) ? KIND_LONG : KIND_NONE;
            default:
                return KIND_NONE;
        }
    }

    static boolean isModelledQuery(String name, String desc) {
        return ("hasQueuedThreads".equals(name) && "()Z".equals(desc))
                || ("hasQueuedPredecessors".equals(name) && "()Z".equals(desc))
                || ("getQueueLength".equals(name) && "()I".equals(desc));
    }

    private static boolean isUnmodelledQuery(String name) {
        switch (name) {
            case "getQueuedThreads":
            case "getExclusiveQueuedThreads":
            case "getSharedQueuedThreads":
            case "getFirstQueuedThread":
            case "isQueued":
            case "hasContended":
            case "owns":
            case "hasWaiters":
            case "getWaitQueueLength":
            case "getWaitingThreads":
                return true;
            default:
                return false;
        }
    }

    /** KIND_INT for AQS and its subclasses, KIND_LONG for AQLS and its subclasses, else KIND_NONE. */
    private static int ownerKind(ClassLoader loader, String owner) {
        if (owner == null || owner.startsWith("[")) {
            return KIND_NONE;
        }
        if (AQS.equals(owner)) {
            return KIND_INT;
        }
        if (AQLS.equals(owner)) {
            return KIND_LONG;
        }
        if (owner.startsWith("java/lang/")) {
            return KIND_NONE;
        }
        if (RewindTypeFilter.isAssignableType(loader, owner, AQS)) {
            return KIND_INT;
        }
        if (RewindTypeFilter.isAssignableType(loader, owner, AQLS)) {
            return KIND_LONG;
        }
        return KIND_NONE;
    }

    private static String simpleName(String internalName) {
        int slash = internalName.lastIndexOf('/');
        return slash >= 0 ? internalName.substring(slash + 1) : internalName;
    }
}
