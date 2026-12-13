package dev.rewind.agent;

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.StringReader;
import java.io.UncheckedIOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.security.MessageDigest;
import java.security.NoSuchAlgorithmException;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.HashMap;
import java.util.HashSet;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Objects;
import java.util.Properties;
import java.util.Set;
import java.util.TreeSet;

/**
 * Immutable registry of executor, scheduler, and async callback descriptors.
 *
 * <p>Loads built-in descriptors from {@code META-INF/rewind-executor-descriptors.json}
 * and optionally merges user-provided JSON or {@code .properties} overrides from
 * {@code -Drewind.executors} or {@code REWIND_EXECUTORS}. Matching operates strictly on
 * JVM internal type names ({@code /}-separated) and {@link HierarchyLookup} without
 * calling {@code Class.forName} on user or framework classes.
 */
public final class ExecutorDescriptorRegistry {

    public static final String BUILTIN_RESOURCE = "META-INF/rewind-executor-descriptors.json";
    public static final String PROP_EXECUTORS = "rewind.executors";
    public static final String ENV_EXECUTORS = "REWIND_EXECUTORS";
    public static final String ENV_EXECUTOR_DESCRIPTORS = "REWIND_EXECUTOR_DESCRIPTORS";

    private static final Set<String> OBJECT_METHODS = Collections.unmodifiableSet(new HashSet<>(Arrays.asList(
            "equals",
            "hashCode",
            "toString",
            "getClass",
            "notify",
            "notifyAll",
            "wait"
    )));

    private static final Set<String> PROPERTIES_SUFFIXES = Collections.unmodifiableSet(new HashSet<>(Arrays.asList(
            "id",
            "owner",
            "matchSubclasses",
            "asyncDispatch",
            "submit",
            "submitMethods",
            "run",
            "runMethods",
            "callback",
            "callbackMethods",
            "taskParam"
    )));

    private static final byte[] HEX_DIGITS = "0123456789abcdef".getBytes(StandardCharsets.US_ASCII);
    private static final Object CACHE_LOCK = new Object();
    private static volatile CachedRegistry cachedRegistry;

    public enum MethodKind {
        SUBMIT,
        RUN,
        CALLBACK
    }

    /**
     * Class-file-header based assignability resolver supplied by the bytecode transformer.
     */
    public interface HierarchyLookup {
        boolean isAssignable(String candidateInternalName, String targetInternalName);
    }

    public static final class MethodRule {
        public final MethodKind kind;
        public final String owner;
        public final String name;
        public final String descriptor;
        public final int taskParam;

        public MethodRule(MethodKind kind, String owner, String name, String descriptor, int taskParam) {
            this.kind = Objects.requireNonNull(kind, "kind");
            this.owner = normalizeOptionalOwner(owner);
            String trimmedName = name == null ? "" : name.trim();
            if (trimmedName.isEmpty()) {
                throw new IllegalArgumentException("MethodRule name must not be blank");
            }
            this.name = trimmedName;
            this.descriptor = normalizeDescriptor(descriptor);
            this.taskParam = taskParam;
        }

        public String effectiveOwner(ExecutorDescriptor parent) {
            if (!isBlank(this.owner)) {
                return this.owner;
            }
            return parent != null ? parent.owner : "";
        }

        int matchDescriptorSpecificity(String methodDesc) {
            if (descriptor == null) {
                return 1;
            }
            if (methodDesc == null) {
                return 0;
            }
            if (descriptor.endsWith(")")) {
                return methodDesc.startsWith(descriptor) ? 2 : 0;
            }
            return descriptor.equals(methodDesc) ? 3 : 0;
        }

        @Override
        public boolean equals(Object o) {
            if (this == o) return true;
            if (!(o instanceof MethodRule)) return false;
            MethodRule that = (MethodRule) o;
            return taskParam == that.taskParam
                    && kind == that.kind
                    && Objects.equals(owner, that.owner)
                    && Objects.equals(name, that.name)
                    && Objects.equals(descriptor, that.descriptor);
        }

        @Override
        public int hashCode() {
            return Objects.hash(kind, owner, name, descriptor, taskParam);
        }

        @Override
        public String toString() {
            return "MethodRule{kind=" + kind
                    + ", owner=" + owner
                    + ", name=" + name
                    + ", descriptor=" + descriptor
                    + ", taskParam=" + taskParam + '}';
        }
    }

    public static final class ExecutorDescriptor {
        public final String id;
        public final String owner;
        public final boolean matchSubclasses;
        public final boolean asyncDispatch;
        public final List<MethodRule> submitMethods;
        public final List<MethodRule> runMethods;
        public final List<MethodRule> callbackMethods;

        public ExecutorDescriptor(
                String id,
                String owner,
                boolean matchSubclasses,
                boolean asyncDispatch,
                List<MethodRule> submitMethods,
                List<MethodRule> runMethods,
                List<MethodRule> callbackMethods
        ) {
            String trimmedId = id == null ? "" : id.trim();
            if (trimmedId.isEmpty()) {
                throw new IllegalArgumentException("ExecutorDescriptor id must not be blank");
            }
            this.id = trimmedId;
            this.owner = normalizeRequiredOwner(owner);
            this.matchSubclasses = matchSubclasses;
            this.asyncDispatch = asyncDispatch;
            this.submitMethods = immutableCopy(submitMethods);
            this.runMethods = immutableCopy(runMethods);
            this.callbackMethods = immutableCopy(callbackMethods);
        }

        @Override
        public boolean equals(Object o) {
            if (this == o) return true;
            if (!(o instanceof ExecutorDescriptor)) return false;
            ExecutorDescriptor that = (ExecutorDescriptor) o;
            return matchSubclasses == that.matchSubclasses
                    && asyncDispatch == that.asyncDispatch
                    && Objects.equals(id, that.id)
                    && Objects.equals(owner, that.owner)
                    && Objects.equals(submitMethods, that.submitMethods)
                    && Objects.equals(runMethods, that.runMethods)
                    && Objects.equals(callbackMethods, that.callbackMethods);
        }

        @Override
        public int hashCode() {
            return Objects.hash(id, owner, matchSubclasses, asyncDispatch, submitMethods, runMethods, callbackMethods);
        }

        @Override
        public String toString() {
            return "ExecutorDescriptor{id=" + id + ", owner=" + owner
                    + ", matchSubclasses=" + matchSubclasses
                    + ", asyncDispatch=" + asyncDispatch + '}';
        }
    }

    public static final class MatchedCall {
        public final ExecutorDescriptor descriptor;
        public final MethodRule rule;

        public MatchedCall(ExecutorDescriptor descriptor, MethodRule rule) {
            this.descriptor = Objects.requireNonNull(descriptor, "descriptor");
            this.rule = Objects.requireNonNull(rule, "rule");
        }
    }

    private static final class IndexedRule {
        final ExecutorDescriptor descriptor;
        final MethodRule rule;
        final String ruleOwner;
        final int orderIndex;

        IndexedRule(ExecutorDescriptor descriptor, MethodRule rule, String ruleOwner, int orderIndex) {
            this.descriptor = descriptor;
            this.rule = rule;
            this.ruleOwner = ruleOwner;
            this.orderIndex = orderIndex;
        }
    }

    private static final class CachedRegistry {
        final String cacheKey;
        final ExecutorDescriptorRegistry registry;

        CachedRegistry(String cacheKey, ExecutorDescriptorRegistry registry) {
            this.cacheKey = cacheKey;
            this.registry = registry;
        }
    }

    private final List<ExecutorDescriptor> descriptors;
    private final Map<String, List<IndexedRule>> callSiteByName;
    private final List<IndexedRule> callSiteWildcards;
    private final Map<String, List<IndexedRule>> methodEntryByName;
    private final List<IndexedRule> methodEntryWildcards;
    private final String fingerprint;

    private ExecutorDescriptorRegistry(List<ExecutorDescriptor> descriptors) {
        this.descriptors = Collections.unmodifiableList(new ArrayList<>(descriptors));
        Map<String, List<IndexedRule>> csByName = new HashMap<>();
        List<IndexedRule> csWildcards = new ArrayList<>();
        Map<String, List<IndexedRule>> meByName = new HashMap<>();
        List<IndexedRule> meWildcards = new ArrayList<>();

        int orderIndex = 0;
        for (ExecutorDescriptor desc : this.descriptors) {
            for (MethodRule rule : desc.submitMethods) {
                String ruleOwner = rule.effectiveOwner(desc);
                if (!isBlank(ruleOwner)) {
                    addIndexedRule(csByName, csWildcards, new IndexedRule(desc, rule, ruleOwner, orderIndex++));
                }
            }
            for (MethodRule rule : desc.callbackMethods) {
                String ruleOwner = rule.effectiveOwner(desc);
                if (!isBlank(ruleOwner)) {
                    addIndexedRule(csByName, csWildcards, new IndexedRule(desc, rule, ruleOwner, orderIndex++));
                }
            }
            for (MethodRule rule : desc.runMethods) {
                if (!isBlank(rule.owner)) {
                    addIndexedRule(csByName, csWildcards, new IndexedRule(desc, rule, rule.owner, orderIndex++));
                }
                String entryOwner = rule.effectiveOwner(desc);
                if (!isBlank(entryOwner)) {
                    addIndexedRule(meByName, meWildcards, new IndexedRule(desc, rule, entryOwner, orderIndex++));
                }
            }
        }

        this.callSiteByName = freezeIndexMap(csByName);
        this.callSiteWildcards = Collections.unmodifiableList(csWildcards);
        this.methodEntryByName = freezeIndexMap(meByName);
        this.methodEntryWildcards = Collections.unmodifiableList(meWildcards);
        this.fingerprint = computeFingerprint(this.descriptors);
    }

    private static void addIndexedRule(
            Map<String, List<IndexedRule>> byName,
            List<IndexedRule> wildcards,
            IndexedRule indexed
    ) {
        if ("*".equals(indexed.rule.name)) {
            wildcards.add(indexed);
            return;
        }
        List<IndexedRule> list = byName.get(indexed.rule.name);
        if (list == null) {
            list = new ArrayList<>(2);
            byName.put(indexed.rule.name, list);
        }
        list.add(indexed);
    }

    private static Map<String, List<IndexedRule>> freezeIndexMap(Map<String, List<IndexedRule>> map) {
        Map<String, List<IndexedRule>> frozen = new HashMap<>(map.size() * 2 + 1);
        for (Map.Entry<String, List<IndexedRule>> e : map.entrySet()) {
            frozen.put(e.getKey(), Collections.unmodifiableList(e.getValue()));
        }
        return Collections.unmodifiableMap(frozen);
    }

    /**
     * Returns the current active registry, automatically reloading if {@code -Drewind.executors},
     * {@code REWIND_EXECUTORS}, or any referenced override file changes (warm-worker safe).
     */
    public static ExecutorDescriptorRegistry getCurrent() {
        String effectiveSpec = resolveEffectiveSpec();
        List<Path> customPaths = parseSpecPaths(effectiveSpec);
        String cacheKey = buildCacheKey(effectiveSpec, customPaths);

        CachedRegistry current = cachedRegistry;
        if (current != null && cacheKey.equals(current.cacheKey)) {
            return current.registry;
        }

        synchronized (CACHE_LOCK) {
            current = cachedRegistry;
            if (current != null && cacheKey.equals(current.cacheKey)) {
                return current.registry;
            }
            ExecutorDescriptorRegistry loaded = loadWithFallback(customPaths);
            cachedRegistry = new CachedRegistry(cacheKey, loaded);
            return loaded;
        }
    }

    /**
     * Loads a standalone registry combining built-in defaults and the given custom file (if non-null).
     * Intended for unit tests; does not mutate the {@link #getCurrent()} cache.
     */
    public static ExecutorDescriptorRegistry loadForTest(Path customPath) {
        List<ExecutorDescriptor> builtins = loadBuiltins();
        if (customPath == null) {
            return new ExecutorDescriptorRegistry(builtins);
        }
        try {
            List<ExecutorDescriptor> custom = loadCustomFile(customPath);
            return new ExecutorDescriptorRegistry(mergeDescriptors(builtins, custom));
        } catch (IOException e) {
            throw new UncheckedIOException("Failed to load executor descriptors from " + customPath, e);
        }
    }

    public List<ExecutorDescriptor> getDescriptors() {
        return descriptors;
    }

    public String getFingerprint() {
        return fingerprint;
    }

    /**
     * Matches a method call site against {@code SUBMIT}, {@code CALLBACK}, and owner-qualified
     * {@code RUN} rules. Exact owner matches always take precedence over subclass/interface matches.
     */
    public MatchedCall matchCallSite(
            String ownerInternalName,
            String methodName,
            String methodDesc,
            HierarchyLookup lookup
    ) {
        return matchRules(
                ownerInternalName,
                methodName,
                methodDesc,
                lookup,
                callSiteByName,
                callSiteWildcards
        );
    }

    /**
     * Matches a method declaration being transformed against {@code RUN} rules.
     */
    public MatchedCall matchMethodEntry(
            String classInternalName,
            String methodName,
            String methodDesc,
            HierarchyLookup lookup
    ) {
        return matchRules(
                classInternalName,
                methodName,
                methodDesc,
                lookup,
                methodEntryByName,
                methodEntryWildcards
        );
    }

    private static MatchedCall matchRules(
            String ownerInternalName,
            String methodName,
            String methodDesc,
            HierarchyLookup lookup,
            Map<String, List<IndexedRule>> byName,
            List<IndexedRule> wildcards
    ) {
        if (isBlank(ownerInternalName) || isBlank(methodName)) {
            return null;
        }
        if ("<init>".equals(methodName) || "<clinit>".equals(methodName) || OBJECT_METHODS.contains(methodName)) {
            return null;
        }
        List<IndexedRule> named = byName.get(methodName);
        if ((named == null || named.isEmpty()) && wildcards.isEmpty()) {
            return null;
        }
        String normalizedOwner = normalizeOptionalOwner(ownerInternalName);
        if (normalizedOwner == null) {
            return null;
        }

        IndexedRule bestExact = findBestMatch(normalizedOwner, methodDesc, named, wildcards, null, true);
        if (bestExact != null) {
            return new MatchedCall(bestExact.descriptor, bestExact.rule);
        }
        if (lookup == null) {
            return null;
        }
        IndexedRule bestSub = findBestMatch(normalizedOwner, methodDesc, named, wildcards, lookup, false);
        return bestSub != null ? new MatchedCall(bestSub.descriptor, bestSub.rule) : null;
    }

    private static IndexedRule findBestMatch(
            String owner,
            String methodDesc,
            List<IndexedRule> named,
            List<IndexedRule> wildcards,
            HierarchyLookup lookup,
            boolean exactOnly
    ) {
        IndexedRule best = null;
        int bestSpec = 0;

        if (named != null) {
            for (int i = 0; i < named.size(); i++) {
                IndexedRule cand = named.get(i);
                int spec = cand.rule.matchDescriptorSpecificity(methodDesc);
                if (spec == 0) {
                    continue;
                }
                if (best != null && !isBetterCandidate(spec, cand.orderIndex, bestSpec, best.orderIndex)) {
                    continue;
                }
                if (matchesOwner(owner, cand, lookup, exactOnly)) {
                    best = cand;
                    bestSpec = spec;
                }
            }
        }
        for (int i = 0; i < wildcards.size(); i++) {
            IndexedRule cand = wildcards.get(i);
            int spec = cand.rule.matchDescriptorSpecificity(methodDesc);
            if (spec == 0) {
                continue;
            }
            if (best != null && !isBetterCandidate(spec, cand.orderIndex, bestSpec, best.orderIndex)) {
                continue;
            }
            if (matchesOwner(owner, cand, lookup, exactOnly)) {
                best = cand;
                bestSpec = spec;
            }
        }
        return best;
    }

    private static boolean isBetterCandidate(int spec, int order, int bestSpec, int bestOrder) {
        if (spec != bestSpec) {
            return spec > bestSpec;
        }
        return order < bestOrder;
    }

    private static boolean matchesOwner(
            String owner,
            IndexedRule cand,
            HierarchyLookup lookup,
            boolean exactOnly
    ) {
        if (exactOnly) {
            return owner.equals(cand.ruleOwner);
        }
        return cand.descriptor.matchSubclasses
                && !owner.equals(cand.ruleOwner)
                && lookup.isAssignable(owner, cand.ruleOwner);
    }

    private static String resolveEffectiveSpec() {
        String prop = System.getProperty(PROP_EXECUTORS);
        if (prop != null) {
            return prop.trim();
        }
        String env = System.getenv(ENV_EXECUTORS);
        if (isBlank(env)) {
            env = System.getenv(ENV_EXECUTOR_DESCRIPTORS);
        }
        return env != null ? env.trim() : "";
    }

    private static List<Path> parseSpecPaths(String spec) {
        if (isBlank(spec)) {
            return Collections.emptyList();
        }
        String[] parts = spec.split("[,;]");
        List<Path> paths = new ArrayList<>(parts.length);
        for (String part : parts) {
            String trimmed = part.trim();
            if (!trimmed.isEmpty()) {
                paths.add(Paths.get(trimmed));
            }
        }
        return paths;
    }

    private static String buildCacheKey(String effectiveSpec, List<Path> paths) {
        if (paths.isEmpty()) {
            return "";
        }
        StringBuilder sb = new StringBuilder(effectiveSpec.length() + paths.size() * 32);
        sb.append(effectiveSpec);
        for (Path p : paths) {
            sb.append('|');
            try {
                Path abs = p.toAbsolutePath().normalize();
                sb.append(abs.toString()).append(':');
                if (Files.exists(abs)) {
                    sb.append(Files.getLastModifiedTime(abs).toMillis())
                            .append(':').append(Files.size(abs));
                } else {
                    sb.append("missing");
                }
            } catch (IOException e) {
                sb.append(p.toString()).append(":err");
            }
        }
        return sb.toString();
    }

    private static ExecutorDescriptorRegistry loadWithFallback(List<Path> customPaths) {
        List<ExecutorDescriptor> builtins = loadBuiltins();
        if (customPaths.isEmpty()) {
            return new ExecutorDescriptorRegistry(builtins);
        }
        List<ExecutorDescriptor> customAll = new ArrayList<>();
        for (Path path : customPaths) {
            if (!Files.exists(path)) {
                System.err.println("[rewind-agent] Warning: executor descriptor file not found: " + path);
                continue;
            }
            try {
                customAll.addAll(loadCustomFile(path));
            } catch (Exception e) {
                System.err.println("[rewind-agent] Warning: failed to load executor descriptors from "
                        + path + ": " + e.getMessage());
            }
        }
        return new ExecutorDescriptorRegistry(mergeDescriptors(builtins, customAll));
    }

    private static List<ExecutorDescriptor> mergeDescriptors(
            List<ExecutorDescriptor> builtins,
            List<ExecutorDescriptor> custom
    ) {
        if (custom.isEmpty()) {
            return builtins;
        }
        // Later custom descriptors override earlier custom entries with the same id.
        LinkedHashMap<String, ExecutorDescriptor> customById = new LinkedHashMap<>();
        for (ExecutorDescriptor d : custom) {
            customById.put(d.id, d);
        }
        Set<String> overriddenBuiltins = new HashSet<>();
        for (ExecutorDescriptor d : builtins) {
            if (customById.containsKey(d.id)) {
                overriddenBuiltins.add(d.id);
            }
        }
        // Place custom descriptors before built-ins so custom subclass/interface rules win ties
        // while preserving built-in ordering for unoverridden descriptors.
        List<ExecutorDescriptor> merged = new ArrayList<>(customById.size() + builtins.size());
        merged.addAll(customById.values());
        for (ExecutorDescriptor d : builtins) {
            if (!overriddenBuiltins.contains(d.id)) {
                merged.add(d);
            }
        }
        return merged;
    }

    private static List<ExecutorDescriptor> loadBuiltins() {
        ClassLoader cl = ExecutorDescriptorRegistry.class.getClassLoader();
        try (InputStream in = cl != null
                ? cl.getResourceAsStream(BUILTIN_RESOURCE)
                : ClassLoader.getSystemResourceAsStream(BUILTIN_RESOURCE)) {
            if (in == null) {
                throw new IllegalStateException("Missing built-in resource: " + BUILTIN_RESOURCE);
            }
            String json = readUtf8(in);
            return parseJsonDescriptors(json);
        } catch (IOException e) {
            throw new UncheckedIOException("Failed to load built-in resource: " + BUILTIN_RESOURCE, e);
        }
    }

    private static List<ExecutorDescriptor> loadCustomFile(Path path) throws IOException {
        String raw = new String(Files.readAllBytes(path), StandardCharsets.UTF_8);
        String fileName = path.getFileName() != null ? path.getFileName().toString().toLowerCase(Locale.ROOT) : "";
        if (fileName.endsWith(".properties")) {
            return parsePropertiesDescriptors(raw);
        }
        String trimmed = raw.trim();
        if (trimmed.isEmpty()) {
            return Collections.emptyList();
        }
        if (trimmed.startsWith("{") || trimmed.startsWith("[")) {
            try {
                return parseJsonDescriptors(trimmed);
            } catch (IOException jsonErr) {
                if (!fileName.endsWith(".json") && looksLikeProperties(trimmed)) {
                    return parsePropertiesDescriptors(raw);
                }
                throw jsonErr;
            }
        }
        if (!fileName.endsWith(".json") || looksLikeProperties(trimmed)) {
            return parsePropertiesDescriptors(raw);
        }
        return parseJsonDescriptors(trimmed);
    }

    private static boolean looksLikeProperties(String content) {
        String[] lines = content.split("\\r?\\n");
        for (String line : lines) {
            String t = line.trim();
            if (t.isEmpty() || t.startsWith("#") || t.startsWith("!")) {
                continue;
            }
            return t.indexOf('=') >= 0;
        }
        return false;
    }

    @SuppressWarnings("unchecked")
    static List<ExecutorDescriptor> parseJsonDescriptors(String rawJson) throws IOException {
        String trimmed = rawJson == null ? "" : rawJson.trim();
        if (trimmed.isEmpty()) {
            return Collections.emptyList();
        }
        String wrapped = trimmed.startsWith("[") ? "{\"executors\":" + trimmed + "}" : trimmed;
        Map<String, Object> root = RewindRunner.parseJsonObject(wrapped);

        Object listObj = root.get("executors");
        if (listObj == null) {
            listObj = root.get("descriptors");
        }
        List<Object> rawList;
        if (listObj instanceof List<?>) {
            rawList = (List<Object>) listObj;
        } else if (listObj == null && (root.containsKey("owner") || root.containsKey("submit")
                || root.containsKey("run") || root.containsKey("callback")
                || root.containsKey("submitMethods") || root.containsKey("runMethods")
                || root.containsKey("callbackMethods"))) {
            rawList = Collections.<Object>singletonList(root);
        } else if (listObj == null) {
            return Collections.emptyList();
        } else {
            throw new IOException("Expected 'executors' array in executor descriptor JSON");
        }

        List<ExecutorDescriptor> out = new ArrayList<>(rawList.size());
        for (int i = 0; i < rawList.size(); i++) {
            Object entry = rawList.get(i);
            if (!(entry instanceof Map<?, ?>)) {
                throw new IOException("Expected JSON object at executors[" + i + "]");
            }
            out.add(parseJsonDescriptor((Map<String, Object>) entry, i));
        }
        return out;
    }

    @SuppressWarnings("unchecked")
    private static ExecutorDescriptor parseJsonDescriptor(Map<String, Object> map, int index) throws IOException {
        String owner = normalizeOptionalOwner(asString(map.get("owner")));
        String id = asString(map.get("id"));
        if (isBlank(id)) {
            id = !isBlank(owner) ? owner.replace('/', '.') : "custom-" + index;
        }
        if (isBlank(owner)) {
            throw new IOException("Missing 'owner' for executor descriptor '" + id + "'");
        }
        boolean matchSubclasses = asBoolean(map.get("matchSubclasses"), true);
        boolean asyncDispatch = asBoolean(map.get("asyncDispatch"), false);
        int defaultTaskParam = asInt(firstNonNull(map.get("taskParam"), map.get("taskParamIndex")), -1);

        List<MethodRule> submit = new ArrayList<>();
        List<MethodRule> run = new ArrayList<>();
        List<MethodRule> callback = new ArrayList<>();

        parseJsonRuleList(firstNonNull(map.get("submit"), map.get("submitMethods")), MethodKind.SUBMIT, defaultTaskParam, submit);
        parseJsonRuleList(firstNonNull(map.get("run"), map.get("runMethods")), MethodKind.RUN, defaultTaskParam, run);
        parseJsonRuleList(firstNonNull(map.get("callback"), map.get("callbackMethods")), MethodKind.CALLBACK, defaultTaskParam, callback);

        Object mixedRules = firstNonNull(map.get("rules"), map.get("methods"));
        if (mixedRules instanceof List<?>) {
            for (Object item : (List<Object>) mixedRules) {
                if (!(item instanceof Map<?, ?>)) {
                    throw new IOException("Entries in 'rules' must be JSON objects for descriptor '" + id + "'");
                }
                Map<String, Object> rm = (Map<String, Object>) item;
                String kindStr = asString(rm.get("kind"));
                MethodKind kind = isBlank(kindStr)
                        ? MethodKind.SUBMIT
                        : MethodKind.valueOf(kindStr.trim().toUpperCase(Locale.ROOT));
                MethodRule parsed = parseJsonRuleObject(rm, kind, defaultTaskParam);
                addRuleByKind(parsed, submit, run, callback);
            }
        }

        return new ExecutorDescriptor(id, owner, matchSubclasses, asyncDispatch, submit, run, callback);
    }

    @SuppressWarnings("unchecked")
    private static void parseJsonRuleList(
            Object value,
            MethodKind kind,
            int defaultTaskParam,
            List<MethodRule> out
    ) throws IOException {
        if (value == null) {
            return;
        }
        if (value instanceof String) {
            for (String entry : splitTopLevelCommas((String) value)) {
                out.add(parseRuleSpec(kind, entry, defaultTaskParam));
            }
            return;
        }
        if (!(value instanceof List<?>)) {
            throw new IOException("Expected array or string for " + kind + " rules");
        }
        for (Object item : (List<Object>) value) {
            if (item instanceof String) {
                out.add(parseRuleSpec(kind, (String) item, defaultTaskParam));
            } else if (item instanceof Map<?, ?>) {
                out.add(parseJsonRuleObject((Map<String, Object>) item, kind, defaultTaskParam));
            } else {
                throw new IOException("Unsupported rule entry in " + kind + " list: " + item);
            }
        }
    }

    private static MethodRule parseJsonRuleObject(
            Map<String, Object> rm,
            MethodKind kind,
            int defaultTaskParam
    ) throws IOException {
        String ruleOwner = normalizeOptionalOwner(asString(rm.get("owner")));
        String rawName = asString(firstNonNull(rm.get("name"), rm.get("method")));
        if (isBlank(rawName)) {
            throw new IOException("Missing 'name' in " + kind + " rule object");
        }
        String rawDesc = asString(firstNonNull(rm.get("descriptor"), rm.get("desc")));
        int taskParam = asInt(firstNonNull(rm.get("taskParam"), rm.get("taskParamIndex")), defaultTaskParam);

        if (isBlank(rawDesc) && rawName.indexOf('(') >= 0) {
            MethodRule specRule = parseRuleSpec(kind, rawName, taskParam);
            String finalOwner = !isBlank(ruleOwner) ? ruleOwner : specRule.owner;
            return new MethodRule(kind, finalOwner, specRule.name, specRule.descriptor, taskParam);
        }
        String normalizedDesc = normalizeDescriptor(rawDesc);
        if (normalizedDesc != null && normalizedDesc.startsWith("(") && normalizedDesc.endsWith(")")) {
            // Allow Java-style param signatures inside "descriptor", e.g. "(java.lang.Runnable)"
            MethodRule specRule = parseRuleSpec(kind, rawName + normalizedDesc, taskParam);
            normalizedDesc = specRule.descriptor;
        }
        return new MethodRule(kind, ruleOwner, rawName.trim(), normalizedDesc, taskParam);
    }

    static List<ExecutorDescriptor> parsePropertiesDescriptors(String rawProps) throws IOException {
        Properties props = new Properties();
        props.load(new StringReader(rawProps));
        if (props.isEmpty()) {
            return Collections.emptyList();
        }

        Map<String, String> flat = new HashMap<>();
        Map<String, Map<String, String>> grouped = new HashMap<>();

        for (String key : props.stringPropertyNames()) {
            String value = props.getProperty(key);
            if (PROPERTIES_SUFFIXES.contains(key)) {
                flat.put(key, value);
                continue;
            }
            int lastDot = key.lastIndexOf('.');
            if (lastDot > 0 && lastDot < key.length() - 1) {
                String prefix = key.substring(0, lastDot).trim();
                String suffix = key.substring(lastDot + 1).trim();
                if (PROPERTIES_SUFFIXES.contains(suffix) && !prefix.isEmpty()) {
                    Map<String, String> bucket = grouped.get(prefix);
                    if (bucket == null) {
                        bucket = new HashMap<>();
                        grouped.put(prefix, bucket);
                    }
                    bucket.put(suffix, value);
                }
            }
        }

        List<ExecutorDescriptor> out = new ArrayList<>();
        if (!flat.isEmpty()) {
            String flatId = flat.get("id");
            if (isBlank(flatId)) {
                flatId = "custom";
            }
            ExecutorDescriptor d = buildDescriptorFromProps(flatId.trim(), flat);
            if (d != null) {
                out.add(d);
            }
        }

        TreeSet<String> sortedIds = new TreeSet<>(grouped.keySet());
        for (String id : sortedIds) {
            ExecutorDescriptor d = buildDescriptorFromProps(id, grouped.get(id));
            if (d != null) {
                out.add(d);
            }
        }
        return out;
    }

    private static ExecutorDescriptor buildDescriptorFromProps(String id, Map<String, String> kv)
            throws IOException {
        String owner = normalizeOptionalOwner(kv.get("owner"));
        if (isBlank(owner)) {
            throw new IOException("Missing 'owner' for properties executor descriptor '" + id + "'");
        }
        boolean matchSubclasses = parseBoolean(kv.get("matchSubclasses"), true);
        boolean asyncDispatch = parseBoolean(kv.get("asyncDispatch"), false);
        int defaultTaskParam = parseInt(kv.get("taskParam"), -1, id + ".taskParam");

        List<MethodRule> submit = parsePropertyRuleList(
                firstNonBlank(kv.get("submit"), kv.get("submitMethods")), MethodKind.SUBMIT, defaultTaskParam);
        List<MethodRule> run = parsePropertyRuleList(
                firstNonBlank(kv.get("run"), kv.get("runMethods")), MethodKind.RUN, defaultTaskParam);
        List<MethodRule> callback = parsePropertyRuleList(
                firstNonBlank(kv.get("callback"), kv.get("callbackMethods")), MethodKind.CALLBACK, defaultTaskParam);

        return new ExecutorDescriptor(id, owner, matchSubclasses, asyncDispatch, submit, run, callback);
    }

    private static List<MethodRule> parsePropertyRuleList(String raw, MethodKind kind, int defaultTaskParam)
            throws IOException {
        if (isBlank(raw)) {
            return Collections.emptyList();
        }
        List<String> entries = splitTopLevelCommas(raw);
        List<MethodRule> rules = new ArrayList<>(entries.size());
        for (String entry : entries) {
            rules.add(parseRuleSpec(kind, entry, defaultTaskParam));
        }
        return rules;
    }

    static MethodRule parseRuleSpec(MethodKind kind, String rawSpec, int taskParam) throws IOException {
        if (isBlank(rawSpec)) {
            throw new IOException("Blank method rule entry");
        }
        String spec = rawSpec.trim();
        String ruleOwner = null;

        int openParen = spec.indexOf('(');
        int hashIdx = spec.indexOf('#');
        if (hashIdx > 0 && (openParen < 0 || hashIdx < openParen)) {
            ruleOwner = normalizeOptionalOwner(spec.substring(0, hashIdx));
            spec = spec.substring(hashIdx + 1).trim();
            openParen = spec.indexOf('(');
        }

        if (openParen < 0) {
            return new MethodRule(kind, ruleOwner, spec, null, taskParam);
        }

        int closeParen = spec.indexOf(')', openParen + 1);
        if (closeParen < 0) {
            throw new IOException("Unmatched '(' in method rule: " + rawSpec);
        }
        String methodName = spec.substring(0, openParen).trim();
        if (methodName.isEmpty()) {
            throw new IOException("Missing method name in rule: " + rawSpec);
        }
        String paramsRaw = spec.substring(openParen + 1, closeParen).trim();
        String retRaw = spec.substring(closeParen + 1).trim();

        String descriptor = buildJvmDescriptor(paramsRaw, retRaw, rawSpec);
        return new MethodRule(kind, ruleOwner, methodName, descriptor, taskParam);
    }

    private static String buildJvmDescriptor(String paramsRaw, String retRaw, String rawSpec) throws IOException {
        if (!retRaw.isEmpty()) {
            if (isValidJvmType(retRaw) && isValidJvmParams(paramsRaw)) {
                return "(" + paramsRaw + ")" + retRaw;
            }
            String convertedParams = convertParamsToJvm(paramsRaw, rawSpec);
            String convertedRet = convertJavaTypeToJvm(retRaw, rawSpec);
            return "(" + convertedParams + ")" + convertedRet;
        }
        if (paramsRaw.isEmpty()) {
            return "()";
        }
        if (shouldParseAsJavaParams(paramsRaw)) {
            return "(" + convertParamsToJvm(paramsRaw, rawSpec) + ")";
        }
        return "(" + paramsRaw + ")";
    }

    private static boolean shouldParseAsJavaParams(String paramsRaw) {
        if (paramsRaw.indexOf(',') >= 0
                || paramsRaw.indexOf('.') >= 0
                || paramsRaw.indexOf(' ') >= 0
                || paramsRaw.endsWith("[]")
                || isJavaPrimitiveOrVoid(paramsRaw)) {
            return true;
        }
        return !isValidJvmParams(paramsRaw);
    }

    private static String convertParamsToJvm(String paramsRaw, String rawSpec) throws IOException {
        if (paramsRaw.isEmpty()) {
            return "";
        }
        if (paramsRaw.indexOf(',') < 0 && isValidJvmParams(paramsRaw) && !isJavaPrimitiveOrVoid(paramsRaw)) {
            return paramsRaw;
        }
        String[] parts = paramsRaw.split(",");
        StringBuilder sb = new StringBuilder();
        for (String part : parts) {
            String trimmed = part.trim();
            if (trimmed.isEmpty()) {
                throw new IOException("Empty parameter type in method rule: " + rawSpec);
            }
            sb.append(convertJavaTypeToJvm(trimmed, rawSpec));
        }
        return sb.toString();
    }

    private static String convertJavaTypeToJvm(String type, String rawSpec) throws IOException {
        String t = type.trim();
        if (t.isEmpty()) {
            throw new IOException("Empty type in method rule: " + rawSpec);
        }
        if (isValidJvmType(t) && !isJavaPrimitiveOrVoid(t)) {
            return t;
        }
        StringBuilder arrays = new StringBuilder();
        while (t.endsWith("[]")) {
            arrays.append('[');
            t = t.substring(0, t.length() - 2).trim();
        }
        String base;
        switch (t) {
            case "boolean": base = "Z"; break;
            case "byte": base = "B"; break;
            case "short": base = "S"; break;
            case "char": base = "C"; break;
            case "int": base = "I"; break;
            case "long": base = "J"; break;
            case "float": base = "F"; break;
            case "double": base = "D"; break;
            case "void": base = "V"; break;
            default:
                if (t.startsWith("L") && t.endsWith(";") && t.length() > 2) {
                    base = t.replace('.', '/');
                } else {
                    base = "L" + t.replace('.', '/') + ";";
                }
                break;
        }
        return arrays.toString() + base;
    }

    private static boolean isJavaPrimitiveOrVoid(String s) {
        switch (s) {
            case "boolean":
            case "byte":
            case "short":
            case "char":
            case "int":
            case "long":
            case "float":
            case "double":
            case "void":
                return true;
            default:
                return false;
        }
    }

    private static boolean isValidJvmParams(String params) {
        int i = 0;
        int len = params.length();
        while (i < len) {
            int next = consumeJvmType(params, i, false);
            if (next < 0) {
                return false;
            }
            i = next;
        }
        return true;
    }

    private static boolean isValidJvmType(String type) {
        return !type.isEmpty() && consumeJvmType(type, 0, true) == type.length();
    }

    private static int consumeJvmType(String s, int pos, boolean allowVoid) {
        int len = s.length();
        if (pos >= len) {
            return -1;
        }
        while (pos < len && s.charAt(pos) == '[') {
            pos++;
        }
        if (pos >= len) {
            return -1;
        }
        char c = s.charAt(pos);
        switch (c) {
            case 'Z':
            case 'B':
            case 'C':
            case 'S':
            case 'I':
            case 'J':
            case 'F':
            case 'D':
                return pos + 1;
            case 'V':
                return allowVoid ? pos + 1 : -1;
            case 'L':
                int semi = s.indexOf(';', pos + 1);
                if (semi <= pos + 1) {
                    return -1;
                }
                for (int k = pos + 1; k < semi; k++) {
                    char ch = s.charAt(k);
                    if (Character.isWhitespace(ch) || ch == '.' || ch == ',') {
                        return -1;
                    }
                }
                return semi + 1;
            default:
                return -1;
        }
    }

    private static List<String> splitTopLevelCommas(String raw) {
        List<String> out = new ArrayList<>();
        int depth = 0;
        int start = 0;
        int len = raw.length();
        for (int i = 0; i < len; i++) {
            char c = raw.charAt(i);
            if (c == '(') {
                depth++;
            } else if (c == ')' && depth > 0) {
                depth--;
            } else if (c == ',' && depth == 0) {
                String part = raw.substring(start, i).trim();
                if (!part.isEmpty()) {
                    out.add(part);
                }
                start = i + 1;
            }
        }
        String tail = raw.substring(start).trim();
        if (!tail.isEmpty()) {
            out.add(tail);
        }
        return out;
    }

    private static void addRuleByKind(
            MethodRule rule,
            List<MethodRule> submit,
            List<MethodRule> run,
            List<MethodRule> callback
    ) {
        switch (rule.kind) {
            case SUBMIT:
                submit.add(rule);
                break;
            case RUN:
                run.add(rule);
                break;
            case CALLBACK:
                callback.add(rule);
                break;
        }
    }

    private static String computeFingerprint(List<ExecutorDescriptor> descriptors) {
        try {
            MessageDigest md = MessageDigest.getInstance("SHA-256");
            for (ExecutorDescriptor d : descriptors) {
                updateString(md, d.id);
                updateString(md, d.owner);
                md.update((byte) (d.matchSubclasses ? 1 : 0));
                md.update((byte) (d.asyncDispatch ? 1 : 0));
                updateRules(md, d.submitMethods);
                updateRules(md, d.runMethods);
                updateRules(md, d.callbackMethods);
            }
            return toLowerHex(md.digest());
        } catch (NoSuchAlgorithmException e) {
            throw new IllegalStateException("SHA-256 unavailable", e);
        }
    }

    private static void updateRules(MessageDigest md, List<MethodRule> rules) {
        updateInt(md, rules.size());
        for (MethodRule r : rules) {
            updateString(md, r.kind.name());
            updateString(md, r.owner != null ? r.owner : "");
            updateString(md, r.name);
            updateString(md, r.descriptor != null ? r.descriptor : "");
            updateInt(md, r.taskParam);
        }
    }

    private static void updateString(MessageDigest md, String s) {
        byte[] bytes = s.getBytes(StandardCharsets.UTF_8);
        updateInt(md, bytes.length);
        md.update(bytes);
    }

    private static void updateInt(MessageDigest md, int v) {
        md.update((byte) (v >>> 24));
        md.update((byte) (v >>> 16));
        md.update((byte) (v >>> 8));
        md.update((byte) v);
    }

    private static String toLowerHex(byte[] bytes) {
        byte[] hex = new byte[bytes.length * 2];
        for (int i = 0; i < bytes.length; i++) {
            int b = bytes[i] & 0xff;
            hex[i * 2] = HEX_DIGITS[b >>> 4];
            hex[i * 2 + 1] = HEX_DIGITS[b & 0x0f];
        }
        return new String(hex, StandardCharsets.US_ASCII);
    }

    private static String readUtf8(InputStream in) throws IOException {
        ByteArrayOutputStream baos = new ByteArrayOutputStream();
        byte[] buf = new byte[4096];
        int n;
        while ((n = in.read(buf)) >= 0) {
            baos.write(buf, 0, n);
        }
        return new String(baos.toByteArray(), StandardCharsets.UTF_8);
    }

    private static String normalizeRequiredOwner(String owner) {
        String normalized = normalizeOptionalOwner(owner);
        if (normalized == null) {
            throw new IllegalArgumentException("Executor owner must not be blank");
        }
        return normalized;
    }

    private static String normalizeOptionalOwner(String owner) {
        if (isBlank(owner)) {
            return null;
        }
        String trimmed = owner.trim();
        return trimmed.indexOf('.') >= 0 ? trimmed.replace('.', '/') : trimmed;
    }

    private static String normalizeDescriptor(String descriptor) {
        if (isBlank(descriptor)) {
            return null;
        }
        String trimmed = descriptor.trim();
        return "*".equals(trimmed) ? null : trimmed;
    }

    private static List<MethodRule> immutableCopy(List<MethodRule> list) {
        if (list == null || list.isEmpty()) {
            return Collections.emptyList();
        }
        return Collections.unmodifiableList(new ArrayList<>(list));
    }

    private static Object firstNonNull(Object a, Object b) {
        return a != null ? a : b;
    }

    private static String firstNonBlank(String a, String b) {
        return !isBlank(a) ? a : b;
    }

    private static String asString(Object o) {
        return o == null ? null : String.valueOf(o);
    }

    private static boolean asBoolean(Object o, boolean defaultVal) {
        if (o == null) {
            return defaultVal;
        }
        if (o instanceof Boolean) {
            return (Boolean) o;
        }
        return parseBoolean(String.valueOf(o), defaultVal);
    }

    private static boolean parseBoolean(String s, boolean defaultVal) {
        if (isBlank(s)) {
            return defaultVal;
        }
        String t = s.trim();
        if ("true".equalsIgnoreCase(t) || "1".equals(t)) {
            return true;
        }
        if ("false".equalsIgnoreCase(t) || "0".equals(t)) {
            return false;
        }
        return defaultVal;
    }

    private static int asInt(Object o, int defaultVal) throws IOException {
        if (o == null) {
            return defaultVal;
        }
        if (o instanceof Number) {
            return ((Number) o).intValue();
        }
        return parseInt(String.valueOf(o), defaultVal, "taskParam");
    }

    private static int parseInt(String s, int defaultVal, String field) throws IOException {
        if (isBlank(s)) {
            return defaultVal;
        }
        try {
            return Integer.parseInt(s.trim());
        } catch (NumberFormatException e) {
            throw new IOException("Invalid integer for " + field + ": " + s, e);
        }
    }

    private static boolean isBlank(String s) {
        if (s == null || s.isEmpty()) {
            return true;
        }
        int len = s.length();
        for (int i = 0; i < len; i++) {
            if (!Character.isWhitespace(s.charAt(i))) {
                return false;
            }
        }
        return true;
    }
}
