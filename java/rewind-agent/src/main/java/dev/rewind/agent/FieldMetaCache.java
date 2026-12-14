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
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;

/**
 * Inspects .class headers (SKIP_CODE | SKIP_DEBUG | SKIP_FRAMES) to identify ACC_FINAL
 * and synthetic fields (e.g. $assertionsDisabled), mutable static fields, and class hierarchy relationships.
 */
public final class FieldMetaCache {
    public static final class ClassFieldInfo {
        final String internalName;
        final String superName;
        final List<String> interfaces;
        final Set<String> declaredFields;
        final Set<String> skipFields;
        final Set<String> volatileFields;
        final Map<String, Integer> fieldAccessByName;
        final boolean isEnum;
        final boolean hasMutableStaticFields;
        final boolean hasClinit;
        final String flagsSummary;

        ClassFieldInfo(
                String superName,
                Set<String> declaredFields,
                Set<String> skipFields,
                Set<String> volatileFields,
                boolean hasMutableStaticFields,
                boolean hasClinit
        ) {
            this(null, superName, null, declaredFields, skipFields, volatileFields, null, false, hasMutableStaticFields, hasClinit);
        }

        ClassFieldInfo(
                String superName,
                Set<String> declaredFields,
                Set<String> skipFields,
                Set<String> volatileFields,
                Map<String, Integer> fieldAccessByName,
                boolean isEnum,
                boolean hasMutableStaticFields,
                boolean hasClinit
        ) {
            this(null, superName, null, declaredFields, skipFields, volatileFields,
                    fieldAccessByName, isEnum, hasMutableStaticFields, hasClinit);
        }

        ClassFieldInfo(
                String internalName,
                String superName,
                List<String> interfaces,
                Set<String> declaredFields,
                Set<String> skipFields,
                Set<String> volatileFields,
                Map<String, Integer> fieldAccessByName,
                boolean isEnum,
                boolean hasMutableStaticFields,
                boolean hasClinit
        ) {
            this.internalName = internalName;
            this.superName = superName;
            this.interfaces = interfaces == null || interfaces.isEmpty()
                    ? Collections.<String>emptyList()
                    : Collections.unmodifiableList(new ArrayList<>(interfaces));
            this.skipFields = skipFields == null || skipFields.isEmpty()
                    ? Collections.emptySet()
                    : Collections.unmodifiableSet(new HashSet<>(skipFields));
            this.volatileFields = volatileFields == null || volatileFields.isEmpty()
                    ? Collections.emptySet()
                    : Collections.unmodifiableSet(new HashSet<>(volatileFields));
            this.fieldAccessByName = fieldAccessByName == null || fieldAccessByName.isEmpty()
                    ? Collections.<String, Integer>emptyMap()
                    : Collections.unmodifiableMap(new HashMap<>(fieldAccessByName));
            this.isEnum = isEnum;
            Set<String> names = new HashSet<>(this.skipFields);
            names.addAll(this.volatileFields);
            if (declaredFields != null) names.addAll(declaredFields);
            this.declaredFields = Collections.unmodifiableSet(names);
            this.hasMutableStaticFields = hasMutableStaticFields;
            this.hasClinit = hasClinit;
            this.flagsSummary = buildFlagsSummary(superName, this.skipFields, this.volatileFields, isEnum, hasMutableStaticFields)
                    + "|d=" + new java.util.TreeSet<>(names);
        }

        public boolean hasMutableStaticFields() {
            return hasMutableStaticFields;
        }

        public boolean hasClinit() {
            return hasClinit;
        }

        public String getInternalName() {
            return internalName;
        }

        public String getSuperName() {
            return superName;
        }

        public boolean isEnum() {
            return isEnum;
        }

        public int fieldAccess(String fieldName) {
            if (fieldName == null) {
                return 0;
            }
            Integer access = fieldAccessByName.get(fieldName);
            return access != null ? access.intValue() : 0;
        }

        private static String buildFlagsSummary(
                String superName,
                Set<String> skipFields,
                Set<String> volatileFields,
                boolean isEnum,
                boolean hasMutableStaticFields
        ) {
            StringBuilder sb = new StringBuilder();
            sb.append(superName != null ? superName : "");
            sb.append("|ms=").append(hasMutableStaticFields ? '1' : '0');
            if (isEnum) {
                sb.append("|e=1");
            }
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
    private final WeakLoaderIdentityMap<ConcurrentHashMap<String, ClassFieldInfo>> loaderCaches =
            new WeakLoaderIdentityMap<>();

    static boolean isVerifiedSyntheticField(
            String ownerInternalName,
            boolean ownerIsEnum,
            int access,
            String fieldName,
            String descriptor) {
        if ((access & Opcodes.ACC_SYNTHETIC) != 0) {
            return true;
        }
        if (fieldName == null) {
            return false;
        }
        if (ownerIsEnum
                && (access & Opcodes.ACC_STATIC) != 0
                && (access & Opcodes.ACC_FINAL) != 0
                && ("$VALUES".equals(fieldName) || "ENUM$VALUES".equals(fieldName))
                && ownerInternalName != null
                && ("[L" + ownerInternalName + ";").equals(descriptor)) {
            return true;
        }
        return false;
    }

    public boolean shouldSkipField(ClassLoader loader, String ownerInternalName, String fieldName) {
        if (fieldName == null) {
            return true;
        }
        ClassFieldInfo declaring = findDeclaringClassInfo(loader, ownerInternalName, fieldName);
        return declaring != null && declaring.skipFields.contains(fieldName);
    }

    /** Resolves declaring-class metadata for {@code fieldName} in {@code ownerInternalName}'s hierarchy, or null. */
    public ClassFieldInfo findDeclaringClassInfo(ClassLoader loader, String ownerInternalName, String fieldName) {
        if (fieldName == null || ownerInternalName == null) {
            return null;
        }
        return findDeclaringClassInfo(loader, ownerInternalName, fieldName, new HashSet<String>(), 0);
    }

    private ClassFieldInfo findDeclaringClassInfo(
            ClassLoader loader,
            String ownerInternalName,
            String fieldName,
            Set<String> visited,
            int depth) {
        String cur = ownerInternalName;
        int curDepth = depth;
        while (cur != null && !"java/lang/Object".equals(cur) && curDepth < 32 && visited.add(cur)) {
            ClassFieldInfo meta = getMeta(loader, cur);
            if (meta == null) {
                break;
            }
            if (meta.declaredFields.contains(fieldName)) {
                return meta;
            }
            for (String iface : meta.interfaces) {
                ClassFieldInfo ifaceMatch = findDeclaringClassInfo(loader, iface, fieldName, visited, curDepth + 1);
                if (ifaceMatch != null) {
                    return ifaceMatch;
                }
            }
            cur = meta.superName;
            curDepth++;
        }
        return null;
    }

    public boolean isVolatileField(ClassLoader loader, String ownerInternalName, String fieldName) {
        if (fieldName == null) {
            return false;
        }
        ClassFieldInfo declaring = findDeclaringClassInfo(loader, ownerInternalName, fieldName);
        return declaring != null && declaring.volatileFields.contains(fieldName);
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
                    new ClassFieldInfo(internalName, superName, null, null, skipFields, volatileFields,
                            null, false, hasMutableStaticFields, hasClinit)
            );
        }
    }

    private ConcurrentHashMap<String, ClassFieldInfo> getCacheForLoader(ClassLoader loader) {
        if (loader == null) {
            return bootstrapCache;
        }
        return loaderCaches.computeIfAbsent(loader, ConcurrentHashMap::new);
    }

    private ClassFieldInfo getMeta(ClassLoader loader, String internalName) {
        ClassFieldInfo info = getCacheForLoader(loader).computeIfAbsent(internalName, name -> loadMeta(loader, name));
        TransformDependencies.recordFieldMeta(internalName, info);
        return info;
    }

    private static ClassFieldInfo loadMeta(ClassLoader loader, String internalName) {
        String resource = internalName + ".class";
        InputStream in = loader == null ? ClassLoader.getSystemResourceAsStream(resource) : loader.getResourceAsStream(resource);
        if (in != null) {
            try (InputStream stream = in) {
                return parseMeta(new ClassReader(stream));
            } catch (IOException ignored) {
                return null;
            } catch (RuntimeException unparseable) {
                // e.g. a JDK newer than the shaded ASM ("Unsupported class file major version"):
                // JDK types fall through to reflection below; anything else stays unknown.
            }
        }
        if (!(internalName.startsWith("java/") || internalName.startsWith("javax/")
                || internalName.startsWith("jdk/") || internalName.startsWith("sun/")
                || internalName.startsWith("com/sun/"))) return null;
        try {
            Class<?> type = Class.forName(internalName.replace('/', '.'), false, null);
            Fields fields = new Fields(internalName, type.isEnum());
            for (java.lang.reflect.Field field : type.getDeclaredFields()) {
                int access = field.getModifiers() | (field.isSynthetic() ? Opcodes.ACC_SYNTHETIC : 0);
                fields.add(access, field.getName(), org.objectweb.asm.Type.getDescriptor(field.getType()));
            }
            Class<?> parent = type.getSuperclass();
            Class<?>[] rawIfaces = type.getInterfaces();
            List<String> ifaces = null;
            if (rawIfaces != null && rawIfaces.length > 0) {
                ifaces = new ArrayList<>(rawIfaces.length);
                for (Class<?> iface : rawIfaces) {
                    ifaces.add(iface.getName().replace('.', '/'));
                }
            }
            return fields.info(parent == null ? null : parent.getName().replace('.', '/'), ifaces, false);
        } catch (ClassNotFoundException | LinkageError | SecurityException ignored) {
            return null;
        }
    }

    private static final class Fields {
        String ownerInternalName;
        boolean ownerIsEnum;
        final Set<String> declared = new HashSet<>();
        final Set<String> skip = new HashSet<>();
        final Set<String> volatiles = new HashSet<>();
        final Map<String, Integer> accessByName = new HashMap<>();
        boolean mutable;

        Fields() {
        }

        Fields(String ownerInternalName, boolean ownerIsEnum) {
            this.ownerInternalName = ownerInternalName;
            this.ownerIsEnum = ownerIsEnum;
        }

        void add(int access, String name, String descriptor) {
            declared.add(name);
            accessByName.put(name, Integer.valueOf(access));
            boolean synthetic = isVerifiedSyntheticField(ownerInternalName, ownerIsEnum, access, name, descriptor);
            boolean immutableBinding = (access & Opcodes.ACC_FINAL) != 0;
            if (synthetic || immutableBinding) skip.add(name);
            else if ((access & Opcodes.ACC_VOLATILE) != 0) volatiles.add(name);
            if (!synthetic && (access & Opcodes.ACC_STATIC) != 0
                    && (!immutableBinding || mutableReference(descriptor))) mutable = true;
        }

        ClassFieldInfo info(String parent, List<String> interfaces, boolean clinit) {
            return new ClassFieldInfo(
                    ownerInternalName, parent, interfaces, declared, skip, volatiles,
                    accessByName, ownerIsEnum, mutable, clinit);
        }
    }

    private static boolean mutableReference(String descriptor) {
        return !dev.rewind.rt.RewindStaticUndoLog.isKnownImmutableDescriptor(descriptor);
    }

    private static ClassFieldInfo parseMeta(ClassReader cr) {
        Fields fields = new Fields();
        String[] superHolder = new String[1];
        List<String> interfacesHolder = new ArrayList<>();
        boolean[] clinit = new boolean[1];
        cr.accept(new ClassVisitor(Opcodes.ASM9) {
            @Override
            public void visit(int version, int access, String name, String signature, String superName, String[] interfaces) {
                fields.ownerInternalName = name;
                fields.ownerIsEnum = (access & Opcodes.ACC_ENUM) != 0;
                superHolder[0] = superName;
                if (interfaces != null) {
                    Collections.addAll(interfacesHolder, interfaces);
                }
            }

            @Override
            public FieldVisitor visitField(int access, String name, String descriptor, String signature, Object value) {
                fields.add(access, name, descriptor);
                return null;
            }

            @Override
            public MethodVisitor visitMethod(int access, String name, String descriptor, String signature, String[] exceptions) {
                if ("<clinit>".equals(name)) {
                    clinit[0] = true;
                }
                return null;
            }
        }, ClassReader.SKIP_CODE | ClassReader.SKIP_DEBUG | ClassReader.SKIP_FRAMES);
        return fields.info(superHolder[0], interfacesHolder, clinit[0]);
    }
}
