package dev.rewind.agent;

import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassVisitor;
import org.objectweb.asm.FieldVisitor;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;

import java.io.IOException;
import java.io.InputStream;
import java.nio.charset.StandardCharsets;
import java.security.MessageDigest;
import java.security.NoSuchAlgorithmException;
import java.util.ArrayList;
import java.util.Collections;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.WeakHashMap;
import java.util.concurrent.ConcurrentHashMap;

/**
 * Inspects .class headers (SKIP_CODE | SKIP_DEBUG | SKIP_FRAMES) to identify ACC_FINAL
 * and synthetic fields (e.g. $assertionsDisabled), mutable static fields, and class hierarchy relationships.
 */
public final class FieldMetaCache {
    public static final class ClassFieldInfo {
        final String superName;
        final Set<String> skipFields;
        final Set<String> volatileFields;
        final boolean hasMutableStaticFields;
        final boolean hasClinit;
        final String flagsSummary;

        ClassFieldInfo(
                String superName,
                Set<String> skipFields,
                Set<String> volatileFields,
                boolean hasMutableStaticFields,
                boolean hasClinit
        ) {
            this.superName = superName;
            this.skipFields = skipFields == null || skipFields.isEmpty()
                    ? Collections.emptySet()
                    : Collections.unmodifiableSet(new HashSet<>(skipFields));
            this.volatileFields = volatileFields == null || volatileFields.isEmpty()
                    ? Collections.emptySet()
                    : Collections.unmodifiableSet(new HashSet<>(volatileFields));
            this.hasMutableStaticFields = hasMutableStaticFields;
            this.hasClinit = hasClinit;
            this.flagsSummary = buildFlagsSummary(superName, this.skipFields, this.volatileFields, hasMutableStaticFields);
        }

        public boolean hasMutableStaticFields() {
            return hasMutableStaticFields;
        }

        public boolean hasClinit() {
            return hasClinit;
        }

        public String getSuperName() {
            return superName;
        }

        private static String buildFlagsSummary(
                String superName,
                Set<String> skipFields,
                Set<String> volatileFields,
                boolean hasMutableStaticFields
        ) {
            StringBuilder sb = new StringBuilder();
            sb.append(superName != null ? superName : "");
            sb.append("|ms=").append(hasMutableStaticFields ? '1' : '0');
            if (!skipFields.isEmpty()) {
                List<String> sortedSkip = new ArrayList<>(skipFields);
                Collections.sort(sortedSkip);
                sb.append("|s=");
                for (int i = 0; i < sortedSkip.size(); i++) {
                    if (i > 0) sb.append(',');
                    sb.append(sortedSkip.get(i));
                }
            }
            if (!volatileFields.isEmpty()) {
                List<String> sortedVol = new ArrayList<>(volatileFields);
                Collections.sort(sortedVol);
                sb.append("|v=");
                for (int i = 0; i < sortedVol.size(); i++) {
                    if (i > 0) sb.append(',');
                    sb.append(sortedVol.get(i));
                }
            }
            return sb.toString();
        }
    }

    private final ConcurrentHashMap<String, ClassFieldInfo> bootstrapCache = new ConcurrentHashMap<>();
    private final Map<ClassLoader, ConcurrentHashMap<String, ClassFieldInfo>> loaderCaches = new WeakHashMap<>();

    public boolean shouldSkipField(ClassLoader loader, String ownerInternalName, String fieldName) {
        if (fieldName.startsWith("$")) {
            return true;
        }
        String cur = ownerInternalName;
        int depth = 0;
        while (cur != null && !"java/lang/Object".equals(cur) && depth < 32) {
            ClassFieldInfo meta = getMeta(loader, cur);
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
            ClassFieldInfo meta = getMeta(loader, cur);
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

    public ClassFieldInfo getClassFieldInfo(ClassLoader loader, String internalName) {
        if (internalName == null) {
            return null;
        }
        return getMeta(loader, internalName);
    }

    public ClassFieldInfo registerClassFromBytes(ClassLoader loader, String internalName, byte[] classBytes) {
        if (internalName == null || classBytes == null) {
            return null;
        }
        ClassFieldInfo info = parseMeta(new ClassReader(classBytes));
        getCacheForLoader(loader).put(internalName, info);
        return info;
    }

    public String computeHierarchyFingerprint(ClassLoader loader, String internalName) {
        if (internalName == null || internalName.isEmpty()) {
            return "0";
        }
        MessageDigest md;
        try {
            md = MessageDigest.getInstance("SHA-256");
        } catch (NoSuchAlgorithmException e) {
            return Integer.toHexString(internalName.hashCode());
        }
        String cur = internalName;
        int depth = 0;
        Set<String> visited = new HashSet<>();
        while (cur != null && !"java/lang/Object".equals(cur) && depth < 32 && visited.add(cur)) {
            md.update(cur.getBytes(StandardCharsets.UTF_8));
            md.update((byte) ':');
            ClassFieldInfo meta = getMeta(loader, cur);
            if (meta == null) {
                break;
            }
            md.update(meta.flagsSummary.getBytes(StandardCharsets.UTF_8));
            md.update((byte) '\n');
            cur = meta.superName;
            depth++;
        }
        byte[] digest = md.digest();
        StringBuilder sb = new StringBuilder(32);
        for (int i = 0; i < 16 && i < digest.length; i++) {
            int b = digest[i] & 0xFF;
            sb.append(Character.forDigit(b >>> 4, 16));
            sb.append(Character.forDigit(b & 0xF, 16));
        }
        return sb.toString();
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
            ClassFieldInfo meta = getMeta(loader, cur);
            if (meta == null) {
                break;
            }
            cur = meta.superName;
            depth++;
        }
        return false;
    }

    void registerClassMeta(String internalName, String superName, Set<String> skipFields, Set<String> volatileFields) {
        registerClassMeta(null, internalName, superName, skipFields, volatileFields, false, false);
    }

    void registerClassMeta(
            ClassLoader loader,
            String internalName,
            String superName,
            Set<String> skipFields,
            Set<String> volatileFields,
            boolean hasMutableStaticFields,
            boolean hasClinit
    ) {
        if (internalName != null) {
            getCacheForLoader(loader).put(
                    internalName,
                    new ClassFieldInfo(superName, skipFields, volatileFields, hasMutableStaticFields, hasClinit)
            );
        }
    }

    private ConcurrentHashMap<String, ClassFieldInfo> getCacheForLoader(ClassLoader loader) {
        if (loader == null) {
            return bootstrapCache;
        }
        synchronized (loaderCaches) {
            return loaderCaches.computeIfAbsent(loader, k -> new ConcurrentHashMap<>());
        }
    }

    private ClassFieldInfo getMeta(ClassLoader loader, String internalName) {
        return getCacheForLoader(loader).computeIfAbsent(internalName, name -> loadMeta(loader, name));
    }

    private static ClassFieldInfo loadMeta(ClassLoader loader, String internalName) {
        String resource = internalName + ".class";
        InputStream in = null;
        if (loader != null) {
            in = loader.getResourceAsStream(resource);
        }
        if (in == null) {
            in = ClassLoader.getSystemResourceAsStream(resource);
        }
        if (in == null) {
            return new ClassFieldInfo(null, Collections.emptySet(), Collections.emptySet(), false, false);
        }
        try (InputStream stream = in) {
            return parseMeta(new ClassReader(stream));
        } catch (IOException e) {
            return new ClassFieldInfo(null, Collections.emptySet(), Collections.emptySet(), false, false);
        }
    }

    private static ClassFieldInfo parseMeta(ClassReader cr) {
        String[] superHolder = new String[1];
        Set<String> skip = new HashSet<>();
        Set<String> volatiles = new HashSet<>();
        boolean[] flags = new boolean[2]; // [0]=hasMutableStaticFields, [1]=hasClinit
        cr.accept(new ClassVisitor(Opcodes.ASM9) {
            @Override
            public void visit(int version, int access, String name, String signature, String superName, String[] interfaces) {
                superHolder[0] = superName;
            }

            @Override
            public FieldVisitor visitField(int access, String name, String descriptor, String signature, Object value) {
                if ((access & (Opcodes.ACC_FINAL | Opcodes.ACC_SYNTHETIC)) != 0) {
                    skip.add(name);
                } else {
                    if ((access & Opcodes.ACC_VOLATILE) != 0) {
                        volatiles.add(name);
                    }
                    if ((access & Opcodes.ACC_STATIC) != 0 && name != null && !name.startsWith("$")) {
                        flags[0] = true;
                    }
                }
                return null;
            }

            @Override
            public MethodVisitor visitMethod(int access, String name, String descriptor, String signature, String[] exceptions) {
                if ("<clinit>".equals(name)) {
                    flags[1] = true;
                }
                return null;
            }
        }, ClassReader.SKIP_CODE | ClassReader.SKIP_DEBUG | ClassReader.SKIP_FRAMES);
        return new ClassFieldInfo(superHolder[0], skip, volatiles, flags[0], flags[1]);
    }
}
