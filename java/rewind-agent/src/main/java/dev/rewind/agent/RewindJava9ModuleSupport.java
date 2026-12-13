package dev.rewind.agent;

import java.lang.instrument.ClassFileTransformer;
import java.lang.instrument.Instrumentation;

public final class RewindJava9ModuleSupport {
    private RewindJava9ModuleSupport() {}

    public static ClassFileTransformer wrapTransformer(ClassFileTransformer delegate, Instrumentation inst) {
        return delegate;
    }
}
