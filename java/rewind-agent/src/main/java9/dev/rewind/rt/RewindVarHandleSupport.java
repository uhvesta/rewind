package dev.rewind.rt;

import java.lang.invoke.MethodType;
import java.lang.invoke.VarHandle;
import java.lang.reflect.Method;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;

/**
 * Java 9+ VarHandle helpers of {@link RewindVarHandles}. Every access goes through
 * {@code toMethodHandle(mode).invokeWithArguments}, so no call-site type is guessed (A1:BC-06) and an exact handle
 * is never invoked with a type it rejects.
 */
final class RewindVarHandleSupport {

    /** {@code VarHandle.hasInvokeExactBehavior()} (JDK 16+), or null. */
    private static final Method HAS_INVOKE_EXACT_BEHAVIOR = resolveHasInvokeExactBehavior();

    private RewindVarHandleSupport() {
    }

    private static Method resolveHasInvokeExactBehavior() {
        try {
            return VarHandle.class.getMethod("hasInvokeExactBehavior");
        } catch (Throwable t) {
            return null;
        }
    }

    /** Plain read of the handle's variable at {@code coords}, or {@link RewindScheduler#UNKNOWN_OLD_VALUE}. */
    static Object readPlain(Object vh, Object[] coords) {
        if (!(vh instanceof VarHandle)) {
            return RewindScheduler.UNKNOWN_OLD_VALUE;
        }
        VarHandle h = (VarHandle) vh;
        try {
            if (!h.isAccessModeSupported(VarHandle.AccessMode.GET)
                    || h.coordinateTypes().size() != coords.length) {
                return RewindScheduler.UNKNOWN_OLD_VALUE;
            }
            return h.toMethodHandle(VarHandle.AccessMode.GET).invokeWithArguments(coords);
        } catch (Throwable t) {
            return RewindScheduler.UNKNOWN_OLD_VALUE;
        }
    }

    /** Number of coordinates of the VarHandle, or -1 if unknown / unavailable. */
    static int coordinateCount(Object vh) {
        if (!(vh instanceof VarHandle)) {
            return -1;
        }
        try {
            return ((VarHandle) vh).coordinateTypes().size();
        } catch (Throwable t) {
            return -1;
        }
    }

    /** Whether {@code accessMode} is a mutating {@code VarHandle.AccessMode} (anything other than plain/volatile/acquire/opaque GET). */
    static boolean isMutatingAccessMode(Object accessMode) {
        if (!(accessMode instanceof VarHandle.AccessMode)) {
            return false;
        }
        VarHandle.AccessMode mode = (VarHandle.AccessMode) accessMode;
        switch (mode) {
            case GET:
            case GET_VOLATILE:
            case GET_ACQUIRE:
            case GET_OPAQUE:
                return false;
            default:
                return true;
        }
    }

    /** Whether {@code vh} supports {@code accessMode}. */
    static boolean isAccessModeSupported(Object vh, Object accessMode) {
        if (!(vh instanceof VarHandle) || !(accessMode instanceof VarHandle.AccessMode)) {
            return false;
        }
        try {
            return ((VarHandle) vh).isAccessModeSupported((VarHandle.AccessMode) accessMode);
        } catch (Throwable t) {
            return false;
        }
    }

    /**
     * Whether the weak CAS {@code name} with {@code args} (coordinates, expected, new; boxed) at a call site of type
     * {@code descriptor} would complete without throwing: access mode supported, call-site type accepted (exact
     * handles: identical; others: primitives identical, references satisfied by the actual values), coordinates
     * valid (a plain read of the same location succeeds) and both values assignable to the variable type.
     */
    static boolean weakCasLegal(Object vh, Object[] args, String name, String descriptor) {
        if (!(vh instanceof VarHandle) || name == null || descriptor == null) {
            return false;
        }
        VarHandle h = (VarHandle) vh;
        try {
            VarHandle.AccessMode mode = VarHandle.AccessMode.valueFromMethodName(name);
            if (!h.isAccessModeSupported(mode) || !h.isAccessModeSupported(VarHandle.AccessMode.GET)) {
                return false;
            }
            MethodType amt = h.accessModeType(mode);
            int n = amt.parameterCount();
            if (n < 2 || args.length != n) {
                return false;
            }
            if (!amt.toMethodDescriptorString().equals(descriptor)) {
                if (hasInvokeExactBehavior(h)) {
                    return false;
                }
                List<String> callSite = parameterDescriptors(descriptor);
                if (callSite == null || callSite.size() != n) {
                    return false;
                }
                for (int i = 0; i < n; i++) {
                    Class<?> p = amt.parameterType(i);
                    if (p.isPrimitive()) {
                        if (!primitiveDescriptor(p).equals(callSite.get(i))) {
                            return false;
                        }
                    } else if (args[i] != null && !p.isInstance(args[i])) {
                        return false;
                    }
                }
            }
            Class<?> varType = h.varType();
            if (!varType.isPrimitive()) {
                for (int i = n - 2; i < n; i++) {
                    if (args[i] != null && !varType.isInstance(args[i])) {
                        return false;
                    }
                }
            }
            h.toMethodHandle(VarHandle.AccessMode.GET).invokeWithArguments(Arrays.copyOf(args, n - 2));
            return true;
        } catch (Throwable t) {
            return false;
        }
    }

    private static boolean hasInvokeExactBehavior(VarHandle h) {
        if (HAS_INVOKE_EXACT_BEHAVIOR == null) {
            return false;
        }
        try {
            return Boolean.TRUE.equals(HAS_INVOKE_EXACT_BEHAVIOR.invoke(h));
        } catch (Throwable t) {
            return true; // cannot tell: treat as exact (no injection)
        }
    }

    private static String primitiveDescriptor(Class<?> p) {
        if (p == int.class) return "I";
        if (p == long.class) return "J";
        if (p == boolean.class) return "Z";
        if (p == byte.class) return "B";
        if (p == short.class) return "S";
        if (p == char.class) return "C";
        if (p == float.class) return "F";
        if (p == double.class) return "D";
        return "V";
    }

    /** Parameter descriptors of a method descriptor, or null when malformed. */
    static List<String> parameterDescriptors(String descriptor) {
        if (!descriptor.startsWith("(")) {
            return null;
        }
        List<String> out = new ArrayList<>();
        int i = 1;
        while (i < descriptor.length() && descriptor.charAt(i) != ')') {
            int start = i;
            while (i < descriptor.length() && descriptor.charAt(i) == '[') {
                i++;
            }
            if (i >= descriptor.length()) {
                return null;
            }
            if (descriptor.charAt(i) == 'L') {
                int semi = descriptor.indexOf(';', i);
                if (semi < 0) {
                    return null;
                }
                i = semi + 1;
            } else {
                i++;
            }
            out.add(descriptor.substring(start, i));
        }
        return i < descriptor.length() ? out : null;
    }
}
