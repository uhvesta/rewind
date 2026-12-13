package dev.rewind.agent;

import dev.rewind.rt.RewindCountDownLatch;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindLinkedTransferQueue;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import dev.rewind.rt.RewindScheduler.Strategy;
import dev.rewind.rt.RewindThread;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.Handle;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;

import java.lang.reflect.Constructor;
import java.lang.reflect.Modifier;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collection;
import java.util.Iterator;
import java.util.List;
import java.util.concurrent.LinkedTransferQueue;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicReference;
import java.util.function.Supplier;

import static org.junit.jupiter.api.Assertions.*;

@Timeout(value = 60, unit = TimeUnit.SECONDS)
public class LinkedTransferQueueAgentTest {

    private static final String LTQ_INTERNAL = "java/util/concurrent/LinkedTransferQueue";

    @FunctionalInterface
    private interface SessionAction {
        void run() throws Throwable;
    }

    private static SessionResult runSession(SessionConfig cfg, SessionAction action) throws Exception {
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            action.run();
        } catch (Throwable t) {
            err = t;
        }
        return sched.endSession(err);
    }

    private static String failureSummary(SessionResult res) {
        if (res.failure == null) {
            return "none";
        }
        return res.failure.kind + ": " + res.failure.message;
    }

    @Test
    void transformerSubstitutesLinkedTransferQueueConstructorsAndMethodRefs() throws Exception {
        String binaryName = "dev.rewind.testgen.LinkedTransferQueueSample";
        String internalName = binaryName.replace('.', '/');

        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V11, Opcodes.ACC_PUBLIC | Opcodes.ACC_FINAL, internalName, null, "java/lang/Object", null);

        // static LinkedTransferQueue<String> createDefault()
        MethodVisitor mvDefault = cw.visitMethod(
                Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "createDefault",
                "()Ljava/util/concurrent/LinkedTransferQueue;",
                null,
                null);
        mvDefault.visitCode();
        mvDefault.visitTypeInsn(Opcodes.NEW, LTQ_INTERNAL);
        mvDefault.visitInsn(Opcodes.DUP);
        mvDefault.visitMethodInsn(Opcodes.INVOKESPECIAL, LTQ_INTERNAL, "<init>", "()V", false);
        mvDefault.visitInsn(Opcodes.ARETURN);
        mvDefault.visitMaxs(0, 0);
        mvDefault.visitEnd();

        // static LinkedTransferQueue<String> createFromCollection(Collection<String> c)
        MethodVisitor mvCollection = cw.visitMethod(
                Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "createFromCollection",
                "(Ljava/util/Collection;)Ljava/util/concurrent/LinkedTransferQueue;",
                null,
                null);
        mvCollection.visitCode();
        mvCollection.visitTypeInsn(Opcodes.NEW, LTQ_INTERNAL);
        mvCollection.visitInsn(Opcodes.DUP);
        mvCollection.visitVarInsn(Opcodes.ALOAD, 0);
        mvCollection.visitMethodInsn(
                Opcodes.INVOKESPECIAL, LTQ_INTERNAL, "<init>", "(Ljava/util/Collection;)V", false);
        mvCollection.visitInsn(Opcodes.ARETURN);
        mvCollection.visitMaxs(0, 0);
        mvCollection.visitEnd();

        // static Supplier<LinkedTransferQueue<String>> supplier() -> LinkedTransferQueue::new
        JvmsemTestSupport.emitMethodRef(
                cw,
                "supplier",
                "Ljava/util/function/Supplier;",
                "get",
                "()Ljava/lang/Object;",
                new Handle(Opcodes.H_NEWINVOKESPECIAL, LTQ_INTERNAL, "<init>", "()V", false),
                "()Ljava/util/concurrent/LinkedTransferQueue;");

        cw.visitEnd();
        byte[] rawBytes = cw.toByteArray();

        ClassLoader loader = LinkedTransferQueueAgentTest.class.getClassLoader();
        byte[] transformed = new RewindClassTransformer().transform(loader, internalName, null, null, rawBytes);
        assertNotNull(transformed, "RewindClassTransformer should transform " + binaryName);

        Class<?> sample = JvmsemTestSupport.define(binaryName, transformed);

        Object q1 = sample.getMethod("createDefault").invoke(null);
        assertInstanceOf(RewindLinkedTransferQueue.class, q1);
        assertInstanceOf(LinkedTransferQueue.class, q1);

        Object q2Obj = sample.getMethod("createFromCollection", Collection.class)
                .invoke(null, Arrays.asList("x", "y"));
        assertInstanceOf(RewindLinkedTransferQueue.class, q2Obj);
        @SuppressWarnings("unchecked")
        LinkedTransferQueue<String> q2 = (LinkedTransferQueue<String>) q2Obj;
        assertEquals(2, q2.size());
        assertEquals("x", q2.poll());
        assertEquals("y", q2.poll());
        assertNull(q2.poll());

        @SuppressWarnings("unchecked")
        Supplier<LinkedTransferQueue<String>> sup =
                (Supplier<LinkedTransferQueue<String>>) sample.getMethod("supplier").invoke(null);
        LinkedTransferQueue<String> q3 = sup.get();
        assertInstanceOf(RewindLinkedTransferQueue.class, q3);

        // Constructor parity: every public/protected constructor on LinkedTransferQueue exists on RewindLinkedTransferQueue.
        for (Constructor<?> jdkCtor : LinkedTransferQueue.class.getDeclaredConstructors()) {
            int mod = jdkCtor.getModifiers();
            if ((mod & (Modifier.PUBLIC | Modifier.PROTECTED)) == 0) {
                continue;
            }
            Constructor<?> rewindCtor =
                    RewindLinkedTransferQueue.class.getDeclaredConstructor(jdkCtor.getParameterTypes());
            if (Modifier.isPublic(mod)) {
                assertTrue(Modifier.isPublic(rewindCtor.getModifiers()),
                        "Expected public constructor parity for " + jdkCtor);
            } else {
                assertTrue((rewindCtor.getModifiers() & (Modifier.PUBLIC | Modifier.PROTECTED)) != 0,
                        "Expected public/protected constructor parity for " + jdkCtor);
            }
        }
    }

    @Test
    void transferQueueScenarioCompletesCooperativelyWithoutUnmanagedBlocking(@TempDir Path dir) throws Exception {
        Strategy[] strategies = new Strategy[]{Strategy.PCT, Strategy.RANDOM};
        for (Strategy strategy : strategies) {
            for (long seed = 0L; seed < 10L; seed++) {
                SessionConfig cfg = new SessionConfig();
                cfg.runDir = dir.resolve(strategy.name() + "-" + seed);
                cfg.strategy = strategy;
                cfg.seed = seed;

                final Strategy currentStrategy = strategy;
                final long currentSeed = seed;
                SessionResult res = runSession(cfg, () -> {
                    LinkedTransferQueue<String> q = new RewindLinkedTransferQueue<>();
                    AtomicReference<Throwable> workerError = new AtomicReference<>();

                    RewindThread producer = new RewindThread(() -> {
                        try {
                            q.transfer("a");
                            q.transfer("b");
                        } catch (Throwable t) {
                            workerError.compareAndSet(null, t);
                        }
                    }, "ltq-producer");

                    RewindThread consumer = new RewindThread(() -> {
                        try {
                            assertEquals("a", q.take());
                            assertEquals("b", q.poll(5, TimeUnit.SECONDS));
                        } catch (Throwable t) {
                            workerError.compareAndSet(null, t);
                        }
                    }, "ltq-consumer");

                    producer.start();
                    consumer.start();
                    RewindHooks.threadJoin(producer, "LinkedTransferQueueAgentTest.java", 196);
                    RewindHooks.threadJoin(consumer, "LinkedTransferQueueAgentTest.java", 197);
                    assertNull(workerError.get(), "Unexpected worker error: " + workerError.get());
                    assertFalse(q.tryTransfer("c", 10, TimeUnit.MILLISECONDS));
                });

                assertEquals("pass", res.status,
                        () -> "strategy=" + currentStrategy + " seed=" + currentSeed
                                + " failure=" + failureSummary(res));
                assertTrue(res.replayable,
                        () -> "Expected replayable=true for strategy=" + currentStrategy + " seed=" + currentSeed);
                assertFalse(res.hadUnmanaged,
                        () -> "Expected hadUnmanaged=false for strategy=" + currentStrategy + " seed=" + currentSeed);
            }
        }
    }

    @Test
    void tryTransferHasWaitingConsumerAndCollectionOperationsBehaveAccurately(@TempDir Path dir) throws Exception {
        SessionConfig cfg = new SessionConfig();
        cfg.runDir = dir.resolve("ops");
        cfg.strategy = Strategy.PCT;
        cfg.seed = 0L;

        SessionResult res = runSession(cfg, () -> {
            RewindLinkedTransferQueue<String> q = new RewindLinkedTransferQueue<>();

            assertFalse(q.tryTransfer("noWaiter"));
            assertTrue(q.isEmpty());
            assertFalse(q.hasWaitingConsumer());
            assertEquals(0, q.getWaitingConsumerCount());

            // 1. Waiter handoff via tryTransfer + hasWaitingConsumer / getWaitingConsumerCount.
            RewindCountDownLatch consumerStarted = new RewindCountDownLatch(1);
            AtomicReference<String> received = new AtomicReference<>();
            AtomicReference<Throwable> consumerError = new AtomicReference<>();

            RewindThread consumer = new RewindThread(() -> {
                try {
                    consumerStarted.countDown();
                    received.set(q.take());
                } catch (Throwable t) {
                    consumerError.compareAndSet(null, t);
                }
            }, "ltq-waiter");

            consumer.start();
            consumerStarted.await();
            while (!q.hasWaitingConsumer()) {
                RewindHooks.threadYield("LinkedTransferQueueAgentTest.java", 245);
            }
            assertEquals(1, q.getWaitingConsumerCount());
            assertTrue(q.tryTransfer("handoff"));
            RewindHooks.threadJoin(consumer, "LinkedTransferQueueAgentTest.java", 249);
            assertNull(consumerError.get(), "Consumer failed: " + consumerError.get());
            assertEquals("handoff", received.get());
            assertFalse(q.hasWaitingConsumer());
            assertEquals(0, q.getWaitingConsumerCount());

            // 2. Non-blocking insertion + collection inspection/mutation operations.
            assertEquals(Integer.MAX_VALUE, q.remainingCapacity());
            assertTrue(q.offer("one"));
            q.put("two");
            assertTrue(q.add("three"));
            assertTrue(q.offer("four", 1, TimeUnit.SECONDS));

            assertFalse(q.isEmpty());
            assertEquals(4, q.size());
            assertEquals("one", q.peek());
            assertTrue(q.contains("two"));
            assertFalse(q.contains("missing"));
            assertFalse(q.contains(null));
            assertArrayEquals(new Object[]{"one", "two", "three", "four"}, q.toArray());
            assertArrayEquals(new String[]{"one", "two", "three", "four"}, q.toArray(new String[0]));
            assertEquals("[one, two, three, four]", q.toString());

            List<String> iterated = new ArrayList<>();
            Iterator<String> it = q.iterator();
            while (it.hasNext()) {
                String value = it.next();
                iterated.add(value);
                if ("two".equals(value)) {
                    it.remove();
                }
            }
            assertEquals(Arrays.asList("one", "two", "three", "four"), iterated);
            assertEquals(3, q.size());
            assertFalse(q.contains("two"));
            assertEquals("[one, three, four]", q.toString());

            assertTrue(q.remove("three"));
            assertFalse(q.remove("three"));
            assertTrue(q.removeIf("four"::equals));
            assertFalse(q.removeIf("four"::equals));
            assertEquals(1, q.size());
            assertEquals("one", q.peek());

            q.offer("two");
            q.offer("three");
            List<String> drained = new ArrayList<>();
            assertEquals(2, q.drainTo(drained, 2));
            assertEquals(Arrays.asList("one", "two"), drained);
            assertEquals(1, q.size());

            List<String> drainedRest = new ArrayList<>();
            assertEquals(1, q.drainTo(drainedRest));
            assertEquals(Arrays.asList("three"), drainedRest);
            assertTrue(q.isEmpty());

            q.offer("x");
            q.offer("y");
            assertEquals(2, q.size());
            q.clear();
            assertTrue(q.isEmpty());
            assertEquals(0, q.size());
            assertNull(q.peek());
            assertEquals("[]", q.toString());

            // 3. Interrupting a blocked transfer(...) throws InterruptedException and removes the cancelled entry.
            RewindCountDownLatch transferStarted = new RewindCountDownLatch(1);
            AtomicBoolean interrupted = new AtomicBoolean(false);
            AtomicReference<Throwable> producerError = new AtomicReference<>();

            RewindThread blockedProducer = new RewindThread(() -> {
                try {
                    transferStarted.countDown();
                    q.transfer("cancelled-item");
                    producerError.compareAndSet(null, new AssertionError("Expected InterruptedException"));
                } catch (InterruptedException expected) {
                    interrupted.set(true);
                } catch (Throwable t) {
                    producerError.compareAndSet(null, t);
                }
            }, "ltq-interrupted-producer");

            blockedProducer.start();
            transferStarted.await();
            while (q.isEmpty()) {
                RewindHooks.threadYield("LinkedTransferQueueAgentTest.java", 334);
            }
            blockedProducer.interrupt();
            RewindHooks.threadJoin(blockedProducer, "LinkedTransferQueueAgentTest.java", 337);
            assertNull(producerError.get(), "Producer failed: " + producerError.get());
            assertTrue(interrupted.get());
            assertTrue(q.isEmpty());
            assertEquals(0, q.size());
            assertNull(q.poll());
        });

        assertEquals("pass", res.status, () -> "failure=" + failureSummary(res));
        assertTrue(res.replayable);
        assertFalse(res.hadUnmanaged);
    }
}
