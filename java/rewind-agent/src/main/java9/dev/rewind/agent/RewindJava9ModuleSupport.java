package dev.rewind.agent;

import java.lang.instrument.ClassFileTransformer;
import java.lang.instrument.IllegalClassFormatException;
import java.lang.instrument.Instrumentation;
import java.security.ProtectionDomain;
import java.util.Collections;
import java.util.WeakHashMap;

public final class RewindJava9ModuleSupport {
    private static final WeakHashMap<Module, Boolean> processed = new WeakHashMap<>();

    private RewindJava9ModuleSupport() {}

    public static ClassFileTransformer wrapTransformer(ClassFileTransformer delegate, Instrumentation inst) {
        if (delegate == null || inst == null) return delegate;
        return new ClassFileTransformer() {
            @Override
            public byte[] transform(Module module, ClassLoader loader, String name, Class<?> type,
                                    ProtectionDomain domain, byte[] bytes) throws IllegalClassFormatException {
                byte[] result = delegate.transform(loader, name, type, domain, bytes);
                if (result != null && module != null && module.isNamed()) {
                    ensureModuleReadsRewind(inst, module);
                }
                return result;
            }
        };
    }

    public static boolean ensureModuleReadsRewind(Instrumentation inst, Module module) {
        if (module == null || inst == null) return false;
        try {
            Module runtime = dev.rewind.rt.RewindHooks.class.getModule();
            if (!module.isNamed() || module.canRead(runtime)) return true;
            synchronized (processed) {
                Boolean previous = processed.get(module);
                if (previous != null) return previous;
                if (!inst.isModifiableModule(module)) return false;
                processed.put(module, false);
                inst.redefineModule(module, Collections.singleton(runtime), Collections.emptyMap(),
                        Collections.emptyMap(), Collections.emptySet(), Collections.emptyMap());
                processed.put(module, true);
                return true;
            }
        } catch (Throwable ignored) {
            return false;
        }
    }
}
