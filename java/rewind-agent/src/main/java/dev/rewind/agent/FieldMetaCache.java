package dev.rewind.agent;

import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassVisitor;
import org.objectweb.asm.FieldVisitor;
import org.objectweb.asm.Opcodes;

import java.io.IOException;
import java.io.InputStream;
import java.util.HashSet;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;

/**
 * Inspects .class headers (SKIP_CODE | SKIP_DEBUG | SKIP_FRAMES) to identify ACC_FINAL
 * and synthetic fields (e.g. $assertionsDisabled) and class hierarchy relationships.
 */
public final class FieldMetaCache {
    private static final class ClassMeta {
        final String superName;
        final Set<String> skipFields;
        final Set<String> volatileFields;

        ClassMeta(String superName, Set<String> skipFields, Set<String> volatileFields) {
            this.superName = superName;
            this.skipFields = skipFields;
            this.volatileFields = volatileFields;
        }
    }

    private final ConcurrentHashMap<String, ClassMeta> cache = new ConcurrentHashMap<>();

    public boolean shouldSkipField(ClassLoader loader, String ownerInternalName, String fieldName) {
        if (fieldName.startsWith("$")) {
            return true;
        }
        String cur = ownerInternalName;
        int depth = 0;
        while (cur != null && !"java/lang/Object".equals(cur) && depth < 32) {
            ClassMeta meta = getMeta(loader, cur);
            if (meta == null) {
                break;
            }
            if (meta.skipFields.contains(fieldName)) {
                return true;
            }
            cur = meta.superName;
            depth++;
        }
        return false;
    }

    public boolean isVolatileField(ClassLoader loader, String ownerInternalName, String fieldName) {
        if (fieldName.startsWith("$")) {
            return false;
        }
        String cur = ownerInternalName;
        int depth = 0;
        while (cur != null && !"java/lang/Object".equals(cur) && depth < 32) {
            ClassMeta meta = getMeta(loader, cur);
            if (meta == null) {
                break;
            }
            if (meta.skipFields.contains(fieldName)) {
                return false;
            }
            if (meta.volatileFields.contains(fieldName)) {
                return true;
            }
            cur = meta.superName;
            depth++;
        }
        return false;
    }

    public boolean isThreadClass(ClassLoader loader, String internalName) {
        return isSubclassOf(loader, internalName, "java/lang/Thread", "dev/rewind/rt/RewindThread");
    }

    public boolean isTimerTaskClass(ClassLoader loader, String internalName) {
        return isSubclassOf(loader, internalName, "java/util/TimerTask");
    }

    public boolean isPhaserClass(ClassLoader loader, String internalName) {
        return isSubclassOf(loader, internalName, "java/util/concurrent/Phaser", "dev/rewind/rt/RewindPhaser");
    }

    public boolean isForkJoinTaskClass(ClassLoader loader, String internalName) {
        return isSubclassOf(loader, internalName, "java/util/concurrent/ForkJoinTask");
    }

    public boolean isThreadLocalClass(ClassLoader loader, String internalName) {
        return isSubclassOf(loader, internalName, "java/lang/ThreadLocal");
    }

    public boolean isSecureRandomClass(ClassLoader loader, String internalName) {
        return isSubclassOf(loader, internalName, "java/security/SecureRandom");
    }

    public boolean isReferenceQueueClass(ClassLoader loader, String internalName) {
        return isSubclassOf(loader, internalName, "java/lang/ref/ReferenceQueue");
    }

    private boolean isSubclassOf(ClassLoader loader, String internalName, String target1) {
        return isSubclassOf(loader, internalName, target1, null);
    }

    private boolean isSubclassOf(ClassLoader loader, String internalName, String target1, String target2) {
        if (target1.equals(internalName) || (target2 != null && target2.equals(internalName))) {
            return true;
        }
        String cur = internalName;
        int depth = 0;
        while (cur != null && !"java/lang/Object".equals(cur) && depth < 32) {
            if (target1.equals(cur) || (target2 != null && target2.equals(cur))) {
                return true;
            }
            ClassMeta meta = getMeta(loader, cur);
            if (meta == null) {
                break;
            }
            cur = meta.superName;
            depth++;
        }
        return false;
    }

    void registerClassMeta(String internalName, String superName, Set<String> skipFields, Set<String> volatileFields) {
        if (internalName != null) {
            cache.put(internalName, new ClassMeta(superName, Set.copyOf(skipFields), Set.copyOf(volatileFields)));
        }
    }

    private ClassMeta getMeta(ClassLoader loader, String internalName) {
        return cache.computeIfAbsent(internalName, name -> loadMeta(loader, name));
    }

    private static ClassMeta loadMeta(ClassLoader loader, String internalName) {
        String resource = internalName + ".class";
        InputStream in = null;
        if (loader != null) {
            in = loader.getResourceAsStream(resource);
        }
        if (in == null) {
            in = ClassLoader.getSystemResourceAsStream(resource);
        }
        if (in == null) {
            return new ClassMeta(null, Set.of(), Set.of());
        }
        try (InputStream stream = in) {
            ClassReader cr = new ClassReader(stream);
            String[] superHolder = new String[1];
            Set<String> skip = new HashSet<>();
            Set<String> volatiles = new HashSet<>();
            cr.accept(new ClassVisitor(Opcodes.ASM9) {
                @Override
                public void visit(int version, int access, String name, String signature, String superName, String[] interfaces) {
                    superHolder[0] = superName;
                }

                @Override
                public FieldVisitor visitField(int access, String name, String descriptor, String signature, Object value) {
                    if ((access & (Opcodes.ACC_FINAL | Opcodes.ACC_SYNTHETIC)) != 0) {
                        skip.add(name);
                    } else if ((access & Opcodes.ACC_VOLATILE) != 0) {
                        volatiles.add(name);
                    }
                    return null;
                }
            }, ClassReader.SKIP_CODE | ClassReader.SKIP_DEBUG | ClassReader.SKIP_FRAMES);
            return new ClassMeta(superHolder[0], skip, volatiles);
        } catch (IOException e) {
            return new ClassMeta(null, Set.of(), Set.of());
        }
    }
}
