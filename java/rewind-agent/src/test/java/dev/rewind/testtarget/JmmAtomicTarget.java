package dev.rewind.testtarget;

import java.util.concurrent.atomic.AtomicBoolean;

/**
 * Real javac-compiled target instrumented by RewindClassTransformer in JmmMemoryAccessHbTest (A2:JMM-03).
 */
public final class JmmAtomicTarget {
    private JmmAtomicTarget() {}

    public static final class Payload {
        public int data;
    }

    /**
     * Message passing through an AtomicBoolean: the producer writes plain data and then {@code set(true)};
     * the consumer reads the flag with {@code get()} and only then reads the data. Correctly synchronized
     * whenever the consumer observes {@code true}. Returns what the consumer observed.
     */
    public static boolean atomicBooleanPublication() throws Exception {
        Payload payload = new Payload();
        AtomicBoolean ready = new AtomicBoolean();
        Thread producer = new Thread(() -> {
            payload.data = 42;
            ready.set(true);
        });
        producer.start();
        Thread.sleep(50L);
        boolean observed = ready.get();
        if (observed && payload.data != 42) {
            throw new AssertionError("published data not visible");
        }
        producer.join();
        return observed;
    }

    /**
     * The producer writes plain data and then calls {@code compareAndExchange(expected, 1)}; the consumer reads
     * the atomic and then the data. Only a SUCCESSFUL exchange publishes (A2:JMM-05). Returns the witness.
     */
    public static int exchangePublication(int expected) throws Exception {
        Payload payload = new Payload();
        java.util.concurrent.atomic.AtomicInteger cell = new java.util.concurrent.atomic.AtomicInteger();
        int[] witness = new int[1];
        Thread producer = new Thread(() -> {
            payload.data = 42;
            witness[0] = cell.compareAndExchange(expected, 1);
        });
        producer.start();
        Thread.sleep(50L);
        int seen = cell.get();
        int data = payload.data;
        producer.join();
        return witness[0] + 0 * seen * data;
    }
}
