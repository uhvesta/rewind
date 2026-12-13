package dev.rewind.agent;

import org.objectweb.asm.ClassReader;
import org.objectweb.asm.Opcodes;

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.net.URI;
import java.net.URL;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.security.CodeSource;
import java.security.ProtectionDomain;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Collections;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;

/**
 * Lightweight class-exclusion and bytecode-header type hierarchy helper shared by
 * {@link RewindClassTransformer} and {@link RewindSyncSketchTransformer}.
 *
 * <p>Kept independent of {@link RewindClassTransformer} so Tier 2 profiling never
 * triggers {@code RewindClassTransformer.<clinit>()}.
 */
final class RewindTypeFilter {

    private static final String REWIND_THREAD = "dev/rewind/rt/RewindThread";

    private static final String[] EXCLUDED_PREFIXES = {
            "dev/rewind/rt/",
            "dev/rewind/agent/",
            "dev/rewind/junit/",
            "dev/rewind/junit4/",
            "dev/rewind/testng/",
            "dev/rewind/shaded/",
            "dev/rewind/gradle/",
            "java/",
            "javax/",
            "jdk/",
            "sun/",
            "com/sun/",
            "org/junit/",
            "junit/",
            "org/testng/",
            "com/beust/",
            "org/hamcrest/",
            "org/assertj/",
            "org/opentest4j/",
            "org/mockito/",
            "net/bytebuddy/",
            "org/objenesis/",
            "worker/org/gradle/",
            "com/gradle/",
            "org/gradle/",
            "kotlin/",
            "com/intellij/rt/coverage/",
            "org/jacoco/",
            "com/vladium/emma/",
            "org/apache/logging/log4j/",
            "ch/qos/logback/",
            "org/slf4j/",
            "org/apache/log4j/",
            "java/util/logging/",
            "io/github/classgraph/",
            "nonapi/io/github/classgraph/",
            "io/kotest/",
            "net/jqwik/",
            "org/spockframework/",
            "org/spekframework/"
    };

    static class TypeInfo {
        final String superName;
        final String[] interfaces;
        final boolean isInterface;

        TypeInfo(String superName, String[] interfaces, boolean isInterface) {
            this.superName = superName;
            this.interfaces = interfaces != null ? interfaces : new String[0];
            this.isInterface = isInterface;
        }
    }

    private static final ConcurrentHashMap<String, TypeInfo> BOOTSTRAP_TYPE_INFO_CACHE =
            new ConcurrentHashMap<String, TypeInfo>();

    private static final WeakLoaderIdentityMap<ConcurrentHashMap<String, TypeInfo>>
            LOADER_TYPE_INFO_CACHES = new WeakLoaderIdentityMap<>();

    private static ConcurrentHashMap<String, TypeInfo> typeCache(ClassLoader loader) {
        if (loader == null) return BOOTSTRAP_TYPE_INFO_CACHE;
        return LOADER_TYPE_INFO_CACHES.computeIfAbsent(loader, ConcurrentHashMap::new);
    }

    private RewindTypeFilter() {
    }

    static boolean isRewindInternal(String internalName) {
        return internalName.startsWith("dev/rewind/rt/")
                || internalName.startsWith("dev/rewind/agent/")
                || internalName.startsWith("dev/rewind/junit/")
                || internalName.startsWith("dev/rewind/junit4/")
                || internalName.startsWith("dev/rewind/testng/")
                || internalName.startsWith("dev/rewind/shaded/")
                || internalName.startsWith("dev/rewind/gradle/");
    }

    static boolean isJdkCore(String internalName) {
        return internalName.startsWith("java/")
                || internalName.startsWith("javax/")
                || internalName.startsWith("jdk/")
                || internalName.startsWith("sun/")
                || internalName.startsWith("com/sun/");
    }

    static boolean isExcluded(String internalName) {
        return isExcludedWithRules(
                internalName,
                null,
                Collections.<String>emptySet(),
                null,
                parsePrefixList(RewindAgent.getAgentIncludeArg()),
                parsePrefixList(RewindAgent.getAgentExcludeArg())
        );
    }

    static boolean isExcludedWithRules(
            String internalName,
            ProtectionDomain pd,
            Set<String> foreignLocations,
            ConcurrentHashMap<String, Boolean> foreignCache,
            List<String> agentIncludes,
            List<String> agentExcludes
    ) {
        if (internalName == null) {
            return true;
        }
        if (isRewindInternal(internalName) || isJdkCore(internalName)) {
            return true;
        }
        if (isForeignAgentProtectionDomain(pd, foreignLocations, foreignCache)) {
            return true;
        }

        int includeLen = maxPrefixMatch(internalName, agentIncludes, "rewind.include");
        int excludeLen = maxPrefixMatch(internalName, agentExcludes, "rewind.exclude");

        if (includeLen > excludeLen) {
            return false;
        }
        if (excludeLen > 0) {
            return true;
        }
        return isExcludedByDefaultRules(internalName);
    }

    static boolean isExplicitlyIncluded(
            String internalName,
            List<String> agentIncludes,
            List<String> agentExcludes
    ) {
        if (internalName == null || isRewindInternal(internalName) || isJdkCore(internalName)) {
            return false;
        }
        int includeLen = maxPrefixMatch(internalName, agentIncludes, "rewind.include");
        int excludeLen = maxPrefixMatch(internalName, agentExcludes, "rewind.exclude");
        return includeLen > 0 && includeLen > excludeLen;
    }

    private static int maxPrefixMatch(String internalName, List<String> agentRules, String sysPropName) {
        int best = longestPrefixMatch(internalName, agentRules);
        String sys = System.getProperty(sysPropName);
        if (sys != null && !sys.isEmpty()) {
            best = Math.max(best, longestPrefixMatch(internalName, parsePrefixList(sys)));
        }
        return best;
    }

    private static boolean isExcludedByDefaultRules(String internalName) {
        if ("org/junit/internal/runners/statements/FailOnTimeout".equals(internalName)
                || internalName.startsWith("org/junit/internal/runners/statements/FailOnTimeout$")) {
            return false;
        }
        if ("org/junit/jupiter/api/AssertTimeoutPreemptively".equals(internalName)
                || internalName.startsWith("org/junit/jupiter/api/AssertTimeoutPreemptively$")) {
            return false;
        }
        if ("org/testng/internal/thread/ThreadUtil".equals(internalName)
                || internalName.startsWith("org/testng/internal/thread/ThreadUtil$")) {
            return false;
        }
        if ("org/codehaus/groovy/util/ReferenceManager".equals(internalName)
                || internalName.startsWith("org/codehaus/groovy/util/ReferenceManager$")) {
            return true;
        }
        if ("org/mockito/internal/verification/VerificationOverTimeImpl".equals(internalName)
                || internalName.startsWith("org/mockito/internal/verification/VerificationOverTimeImpl$")
                || "org/mockito/internal/util/Timer".equals(internalName)
                || internalName.startsWith("org/mockito/internal/util/Timer$")) {
            return false;
        }
        if (internalName.startsWith("kotlin/concurrent/")
                || internalName.startsWith("kotlin/time/")
                || "kotlin/internal/jdk8/JDK8PlatformImplementations".equals(internalName)
                || "kotlin/internal/PlatformImplementations".equals(internalName)) {
            return false;
        }
        if (internalName.contains("$MockitoMock$")
                || internalName.contains("$ByteBuddy$")
                || internalName.contains("$$EnhancerBy")
                || internalName.contains("$$FastClassBy")) {
            return true;
        }
        for (String prefix : EXCLUDED_PREFIXES) {
            if (internalName.startsWith(prefix)) {
                return true;
            }
        }
        return false;
    }

    static List<String> parsePrefixList(String raw) {
        if (raw == null || raw.isEmpty()) {
            return Collections.emptyList();
        }
        String[] parts = raw.split("[,;]");
        List<String> out = new ArrayList<String>(parts.length);
        for (String part : parts) {
            String p = part.trim().replace('.', '/');
            while (p.startsWith("/")) {
                p = p.substring(1);
            }
            if (p.endsWith("/*")) {
                p = p.substring(0, p.length() - 1);
            }
            if (!p.isEmpty()) {
                out.add(p);
            }
        }
        return out.isEmpty() ? Collections.<String>emptyList() : out;
    }

    private static int longestPrefixMatch(String internalName, List<String> prefixes) {
        if (prefixes == null || prefixes.isEmpty()) {
            return 0;
        }
        int best = 0;
        for (String p : prefixes) {
            boolean matches;
            int len;
            if (p.endsWith("/")) {
                matches = internalName.startsWith(p);
                len = p.length() - 1;
            } else {
                matches = internalName.equals(p)
                        || internalName.startsWith(p + "/")
                        || internalName.startsWith(p + "$");
                len = p.length();
            }
            if (matches && len > best) {
                best = len;
            }
        }
        return best;
    }

    static boolean isForeignAgentProtectionDomain(
            ProtectionDomain pd,
            Set<String> foreignLocations,
            ConcurrentHashMap<String, Boolean> foreignCache
    ) {
        if (foreignLocations == null || foreignLocations.isEmpty() || pd == null) {
            return false;
        }
        CodeSource cs = pd.getCodeSource();
        if (cs == null || cs.getLocation() == null) {
            return false;
        }
        URL locUrl = cs.getLocation();
        String key = locUrl.toExternalForm();
        if (foreignCache != null) {
            Boolean cached = foreignCache.get(key);
            if (cached != null) {
                return cached.booleanValue();
            }
        }
        boolean matched = matchesForeignAgentLocation(locUrl, foreignLocations);
        if (foreignCache != null) {
            foreignCache.putIfAbsent(key, Boolean.valueOf(matched));
        }
        return matched;
    }

    private static boolean matchesForeignAgentLocation(URL locUrl, Set<String> foreignLocations) {
        String spec = locUrl.toExternalForm();
        if (foreignLocations.contains(spec)) {
            return true;
        }
        if (spec.startsWith("jar:")) {
            int bang = spec.indexOf("!/");
            spec = bang >= 0 ? spec.substring(4, bang) : spec.substring(4);
        }
        try {
            URI uri = new URI(spec);
            if (foreignLocations.contains(uri.toString())) {
                return true;
            }
            if ("file".equalsIgnoreCase(uri.getScheme())) {
                Path p = Paths.get(uri);
                Path norm;
                try {
                    norm = p.toRealPath().normalize();
                } catch (Throwable ignored) {
                    norm = p.toAbsolutePath().normalize();
                }
                return foreignLocations.contains(norm.toString())
                        || foreignLocations.contains(norm.toUri().toString());
            }
        } catch (Throwable ignored) {
        }
        return false;
    }

    static void cacheTypeInfo(String name, String superName, String[] interfaces, boolean isInterface) {
        cacheTypeInfo(null, name, superName, interfaces, isInterface);
    }

    static void cacheTypeInfo(ClassLoader loader, String name, String superName, String[] interfaces, boolean isInterface) {
        if (name != null) {
            typeCache(loader).put(name, new TypeInfo(superName, interfaces, isInterface));
        }
    }

    static TypeInfo readTypeInfo(ClassLoader loader, String internalName) {
        TypeInfo info = readTypeInfoUnrecorded(loader, internalName);
        TransformDependencies.recordTypeInfo(internalName, info);
        return info;
    }

    private static TypeInfo readTypeInfoUnrecorded(ClassLoader loader, String internalName) {
        if (internalName == null) {
            return null;
        }
        ConcurrentHashMap<String, TypeInfo> cache = typeCache(loader);
        TypeInfo cached = cache.get(internalName);
        if (cached != null) {
            return cached;
        }
        String resource = internalName + ".class";
        InputStream in = null;
        if (loader != null) {
            try {
                in = loader.getResourceAsStream(resource);
            } catch (Throwable ignored) {
                in = null;
            }
        }
        // Only the bootstrap universe may be resolved through the system loader's resources (which
        // delegate to the boot path first). A non-null loader that cannot serve the bytes is not known
        // to delegate to the system loader; its own copy of this name may have another hierarchy, so the
        // answer is "unknown" (null) and each call site takes its conservative branch.
        if (in == null && loader == null) {
            try {
                in = ClassLoader.getSystemResourceAsStream(resource);
            } catch (Throwable ignored) {
                in = null;
            }
        }
        if (in != null) {
            try (InputStream stream = in) {
                byte[] bytes = readAllBytesJava8(stream);
                TypeInfo info;
                if (dev.rewind.rt.RewindInstrumentationCoverage.unsupportedClassVersionReason(bytes) != null) {
                    info = parseRawClassHeader(bytes);
                } else {
                    try {
                        ClassReader reader = new ClassReader(bytes);
                        info = new TypeInfo(
                                reader.getSuperName(),
                                reader.getInterfaces(),
                                (reader.getAccess() & Opcodes.ACC_INTERFACE) != 0
                        );
                    } catch (IllegalArgumentException e) {
                        info = parseRawClassHeader(bytes);
                    }
                }
                if (info != null) {
                    cache.put(internalName, info);
                    return info;
                }
            } catch (Throwable ignored) {
                // Fall through to bootstrap fallback if eligible
            }
        }
        if (internalName.startsWith("java/")
                || internalName.startsWith("javax/")
                || internalName.startsWith("jdk/") || internalName.startsWith("sun/")
                || internalName.startsWith("com/sun/")) {
            TypeInfo info = readBootstrapTypeInfo(internalName);
            if (info != null) {
                cache.put(internalName, info);
                return info;
            }
        }
        return null;
    }

    private static byte[] readAllBytesJava8(InputStream in) throws IOException {
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        byte[] buf = new byte[4096];
        int n;
        while ((n = in.read(buf)) >= 0) {
            if (n > 0) {
                out.write(buf, 0, n);
            }
        }
        return out.toByteArray();
    }

    private static int u2(byte[] bytes, int off) {
        return ((bytes[off] & 0xFF) << 8) | (bytes[off + 1] & 0xFF);
    }

    private static String resolveClassName(int cpIndex, int[] classNameIdx, String[] utf8) {
        if (cpIndex <= 0 || cpIndex >= classNameIdx.length) {
            return null;
        }
        int nameIdx = classNameIdx[cpIndex];
        if (nameIdx <= 0 || nameIdx >= utf8.length) {
            return null;
        }
        return utf8[nameIdx];
    }

    static TypeInfo parseRawClassHeader(byte[] bytes) {
        if (bytes == null || bytes.length < 16
                || (bytes[0] & 0xFF) != 0xCA || (bytes[1] & 0xFF) != 0xFE
                || (bytes[2] & 0xFF) != 0xBA || (bytes[3] & 0xFF) != 0xBE) {
            return null;
        }
        int cpCount = u2(bytes, 8);
        if (cpCount < 1) {
            return null;
        }
        String[] utf8 = new String[cpCount];
        int[] classNameIdx = new int[cpCount];
        int off = 10;
        for (int i = 1; i < cpCount; i++) {
            if (off >= bytes.length) {
                return null;
            }
            int tag = bytes[off++] & 0xFF;
            switch (tag) {
                case 1: {
                    if (off + 2 > bytes.length) {
                        return null;
                    }
                    int len = u2(bytes, off);
                    off += 2;
                    if (off + len > bytes.length) {
                        return null;
                    }
                    utf8[i] = new String(bytes, off, len, StandardCharsets.UTF_8);
                    off += len;
                    break;
                }
                case 3:
                case 4:
                case 9:
                case 10:
                case 11:
                case 12:
                case 17:
                case 18:
                    if (off + 4 > bytes.length) {
                        return null;
                    }
                    off += 4;
                    break;
                case 5:
                case 6:
                    if (off + 8 > bytes.length) {
                        return null;
                    }
                    off += 8;
                    i++;
                    break;
                case 7:
                    if (off + 2 > bytes.length) {
                        return null;
                    }
                    classNameIdx[i] = u2(bytes, off);
                    off += 2;
                    break;
                case 8:
                case 16:
                case 19:
                case 20:
                    if (off + 2 > bytes.length) {
                        return null;
                    }
                    off += 2;
                    break;
                case 15:
                    if (off + 3 > bytes.length) {
                        return null;
                    }
                    off += 3;
                    break;
                default:
                    return null;
            }
        }
        if (off + 8 > bytes.length) {
            return null;
        }
        int accessFlags = u2(bytes, off);
        int thisClass = u2(bytes, off + 2);
        int superClass = u2(bytes, off + 4);
        int ifaceCount = u2(bytes, off + 6);
        off += 8;
        if (thisClass < 0 || off + ifaceCount * 2 > bytes.length) {
            return null;
        }
        String superName = superClass == 0 ? null : resolveClassName(superClass, classNameIdx, utf8);
        List<String> ifaces = new ArrayList<String>(ifaceCount);
        for (int i = 0; i < ifaceCount; i++) {
            String iface = resolveClassName(u2(bytes, off), classNameIdx, utf8);
            off += 2;
            if (iface != null) {
                ifaces.add(iface);
            }
        }
        String[] interfaces = ifaces.toArray(new String[ifaces.size()]);
        return new TypeInfo(superName, interfaces, (accessFlags & Opcodes.ACC_INTERFACE) != 0);
    }

    static TypeInfo readBootstrapTypeInfo(String internalName) {
        try {
            Class<?> cls = Class.forName(internalName.replace('/', '.'), false, null);
            Class<?> superCls = cls.getSuperclass();
            String superName = cls.isInterface()
                    ? "java/lang/Object"
                    : (superCls != null ? superCls.getName().replace('.', '/') : null);
            Class<?>[] ifaces = cls.getInterfaces();
            String[] ifaceNames = new String[ifaces.length];
            for (int i = 0; i < ifaces.length; i++) {
                ifaceNames[i] = ifaces[i].getName().replace('.', '/');
            }
            return new TypeInfo(superName, ifaceNames, cls.isInterface());
        } catch (Throwable ignored) {
            return null;
        }
    }

    static boolean isThreadSubclass(ClassLoader loader, String superName) {
        String cur = superName;
        int depth = 0;
        while (cur != null && !"java/lang/Object".equals(cur) && depth < 64) {
            if ("java/lang/Thread".equals(cur) || REWIND_THREAD.equals(cur)) {
                return true;
            }
            TypeInfo info = readTypeInfo(loader, cur);
            if (info == null) {
                return false;
            }
            cur = info.superName;
            depth++;
        }
        return false;
    }

    static boolean isAssignableType(ClassLoader loader, String candidateInternalName, String targetInternalName) {
        return isAssignableType(loader, candidateInternalName, targetInternalName, null);
    }

    static boolean isAssignableType(
            ClassLoader loader,
            String candidateInternalName,
            String targetInternalName,
            Map<String, String> reverseTypeRewrites
    ) {
        if (candidateInternalName == null || targetInternalName == null) {
            return false;
        }
        String mappedCandidate = reverseTypeRewrites != null ? reverseTypeRewrites.get(candidateInternalName) : null;
        String candidate = mappedCandidate != null ? mappedCandidate : candidateInternalName;
        String mappedTarget = reverseTypeRewrites != null ? reverseTypeRewrites.get(targetInternalName) : null;
        String target = mappedTarget != null ? mappedTarget : targetInternalName;
        if (target.equals(candidate) || "java/lang/Object".equals(target)) {
            return true;
        }
        ArrayDeque<String> queue = new ArrayDeque<String>();
        HashSet<String> visited = new HashSet<String>();
        queue.add(candidate);
        visited.add(candidate);
        while (!queue.isEmpty()) {
            String cur = queue.poll();
            TypeInfo info = readTypeInfo(loader, cur);
            if (info == null) {
                continue;
            }
            if (info.superName != null) {
                if (target.equals(info.superName)) {
                    return true;
                }
                if (visited.add(info.superName)) {
                    queue.add(info.superName);
                }
            }
            for (String iface : info.interfaces) {
                if (target.equals(iface)) {
                    return true;
                }
                if (visited.add(iface)) {
                    queue.add(iface);
                }
            }
        }
        return false;
    }
}
