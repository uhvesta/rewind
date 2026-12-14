package dev.rewind.rt;

import java.util.ArrayList;
import java.util.Collections;
import java.util.Comparator;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Objects;
import java.util.Set;

/**
 * Surgical BCI-targeted scheduling strategy and TargetBciSpec parser.
 * Coordinates thread parking at WINDOW_OPEN_AFTER until a peer hits CONFLICT_WRITE,
 * exposing check-then-act / TOCTOU / atomicity race windows deterministically.
 * Zero external dependencies (java.base only).
 */
public final class RewindSurgicalStrategy {

    public static final int ROLE_WINDOW_OPEN_AFTER = 0;
    public static final int ROLE_WINDOW_CLOSE_BEFORE = 1;
    public static final int ROLE_CONFLICT_WRITE = 2;

    public enum Role {
        WINDOW_OPEN_AFTER(ROLE_WINDOW_OPEN_AFTER),
        WINDOW_CLOSE_BEFORE(ROLE_WINDOW_CLOSE_BEFORE),
        CONFLICT_WRITE(ROLE_CONFLICT_WRITE);

        private final int code;

        Role(int code) {
            this.code = code;
        }

        public int code() {
            return code;
        }

        public static Role parse(String raw) {
            if (RewindCompat.isBlank(raw)) {
                throw new IllegalArgumentException("Surgical role must not be blank");
            }
            String norm = raw.trim().toUpperCase(Locale.ROOT).replace('-', '_');
            switch (norm) {
                case "WINDOW_OPEN_AFTER":
                case "0":
                    return WINDOW_OPEN_AFTER;
                case "WINDOW_CLOSE_BEFORE":
                case "1":
                    return WINDOW_CLOSE_BEFORE;
                case "CONFLICT_WRITE":
                case "2":
                    return CONFLICT_WRITE;
                default:
                    throw new IllegalArgumentException("Unknown surgical role: " + raw);
            }
        }

        public static Role fromCode(int code) {
            switch (code) {
                case ROLE_WINDOW_OPEN_AFTER:
                    return WINDOW_OPEN_AFTER;
                case ROLE_WINDOW_CLOSE_BEFORE:
                    return WINDOW_CLOSE_BEFORE;
                case ROLE_CONFLICT_WRITE:
                    return CONFLICT_WRITE;
                default:
                    return null;
            }
        }
    }

    public static final class TargetBci {
        public final String className;
        public final String methodName;
        public final String methodDesc;
        public final int bci;
        public final Role role;
        public final int roleCode;
        public final String key;

        public TargetBci(String className, String methodName, String methodDesc, int bci, Role role) {
            if (RewindCompat.isBlank(className)) {
                throw new IllegalArgumentException("className must not be blank");
            }
            if (RewindCompat.isBlank(methodName)) {
                throw new IllegalArgumentException("methodName must not be blank");
            }
            if (role == null) {
                throw new IllegalArgumentException("role must not be null");
            }
            this.className = normalizeClassName(className);
            this.methodName = methodName.trim();
            this.methodDesc = methodDesc != null ? methodDesc.trim() : "";
            this.bci = bci;
            this.role = role;
            this.roleCode = role.code();
            this.key = this.className + "#" + this.methodName + "#" + this.methodDesc
                    + "@" + this.bci + ":" + this.role.name();
        }

        public boolean matchesDesc(String desc) {
            if (methodDesc.isEmpty() || "*".equals(methodDesc)) {
                return true;
            }
            if (desc == null || desc.isEmpty() || "*".equals(desc)) {
                return true;
            }
            return methodDesc.equals(desc);
        }

        @Override
        public boolean equals(Object other) {
            if (this == other) return true;
            if (!(other instanceof TargetBci)) return false;
            TargetBci o = (TargetBci) other;
            return bci == o.bci
                    && role == o.role
                    && className.equals(o.className)
                    && methodName.equals(o.methodName)
                    && methodDesc.equals(o.methodDesc);
        }

        @Override
        public int hashCode() {
            return Objects.hash(className, methodName, methodDesc, Integer.valueOf(bci), role);
        }

        @Override
        public String toString() {
            return key;
        }
    }

    public static final class TargetSpec {
        public static final TargetSpec EMPTY = new TargetSpec(Collections.<TargetBci>emptyList());

        private final List<TargetBci> entries;
        private final Set<String> classNames;
        private final Map<String, List<TargetBci>> byClassMethod;
        private final Map<String, List<TargetBci>> byClassMethodBci;
        private final String fingerprint;

        public TargetSpec(List<TargetBci> entries) {
            if (entries == null || entries.isEmpty()) {
                this.entries = Collections.emptyList();
                this.classNames = Collections.emptySet();
                this.byClassMethod = Collections.emptyMap();
                this.byClassMethodBci = Collections.emptyMap();
                this.fingerprint = "none";
                return;
            }
            List<TargetBci> copy = new ArrayList<>(entries);
            Set<String> classes = new HashSet<>();
            Map<String, List<TargetBci>> methodMap = new HashMap<>();
            Map<String, List<TargetBci>> bciMap = new HashMap<>();
            List<String> keys = new ArrayList<>(copy.size());
            for (TargetBci entry : copy) {
                if (entry == null) {
                    continue;
                }
                classes.add(entry.className);
                String cmKey = entry.className + "#" + entry.methodName;
                List<TargetBci> mList = methodMap.get(cmKey);
                if (mList == null) {
                    mList = new ArrayList<>(2);
                    methodMap.put(cmKey, mList);
                }
                mList.add(entry);

                String cmbKey = cmKey + "@" + entry.bci;
                List<TargetBci> bList = bciMap.get(cmbKey);
                if (bList == null) {
                    bList = new ArrayList<>(2);
                    bciMap.put(cmbKey, bList);
                }
                bList.add(entry);
                keys.add(entry.key);
            }
            Collections.sort(keys);
            StringBuilder fp = new StringBuilder();
            for (int i = 0; i < keys.size(); i++) {
                if (i > 0) {
                    fp.append('|');
                }
                fp.append(keys.get(i));
            }
            copy.sort(new Comparator<TargetBci>() {
                @Override
                public int compare(TargetBci a, TargetBci b) {
                    return a.key.compareTo(b.key);
                }
            });
            this.entries = Collections.unmodifiableList(copy);
            this.classNames = Collections.unmodifiableSet(classes);
            this.byClassMethod = methodMap;
            this.byClassMethodBci = bciMap;
            this.fingerprint = keys.isEmpty() ? "none" : fp.toString();
        }

        public boolean isEmpty() {
            return entries.isEmpty();
        }

        public int size() {
            return entries.size();
        }

        public List<TargetBci> entries() {
            return entries;
        }

        public boolean targetsClass(String internalClassName) {
            if (entries.isEmpty() || RewindCompat.isBlank(internalClassName)) {
                return false;
            }
            return classNames.contains(normalizeClassName(internalClassName));
        }

        public boolean targetsMethod(String internalClassName, String methodName, String methodDesc) {
            if (entries.isEmpty() || RewindCompat.isBlank(internalClassName) || RewindCompat.isBlank(methodName)) {
                return false;
            }
            String cmKey = normalizeClassName(internalClassName) + "#" + methodName.trim();
            List<TargetBci> list = byClassMethod.get(cmKey);
            if (list == null) {
                return false;
            }
            for (int i = 0; i < list.size(); i++) {
                if (list.get(i).matchesDesc(methodDesc)) {
                    return true;
                }
            }
            return false;
        }

        public List<TargetBci> getRolesForBci(String internalClassName, String methodName, String methodDesc, int bci) {
            if (entries.isEmpty() || RewindCompat.isBlank(internalClassName) || RewindCompat.isBlank(methodName)) {
                return Collections.emptyList();
            }
            String cmbKey = normalizeClassName(internalClassName) + "#" + methodName.trim() + "@" + bci;
            List<TargetBci> list = byClassMethodBci.get(cmbKey);
            if (list == null || list.isEmpty()) {
                return Collections.emptyList();
            }
            List<TargetBci> matched = null;
            for (int i = 0; i < list.size(); i++) {
                TargetBci item = list.get(i);
                if (item.matchesDesc(methodDesc)) {
                    if (matched == null) {
                        matched = new ArrayList<>(list.size());
                    }
                    matched.add(item);
                }
            }
            return matched != null ? Collections.unmodifiableList(matched) : Collections.<TargetBci>emptyList();
        }

        public String fingerprint() {
            return fingerprint;
        }
    }

    private static volatile String cachedPropRaw = null;
    private static volatile TargetSpec cachedPropSpec = TargetSpec.EMPTY;

    public static TargetSpec currentFromSystemProperty() {
        String raw = System.getProperty("rewind.targetBciSet");
        if (RewindCompat.isBlank(raw)) {
            raw = System.getenv("REWIND_TARGET_BCI_SET");
        }
        if (RewindCompat.isBlank(raw)) {
            return TargetSpec.EMPTY;
        }
        String trimmed = raw.trim();
        if (trimmed.equals(cachedPropRaw)) {
            return cachedPropSpec;
        }
        TargetSpec parsed = parse(trimmed);
        cachedPropSpec = parsed;
        cachedPropRaw = trimmed;
        return parsed;
    }

    public static TargetSpec parse(String raw) {
        if (RewindCompat.isBlank(raw)) {
            return TargetSpec.EMPTY;
        }
        String trimmed = raw.trim();
        if (trimmed.startsWith("[")) {
            return parseJsonArray(trimmed);
        }
        if (trimmed.startsWith("{")) {
            // Object form written by `rewind inspect slice --output-bci-set`: {"breakpoints":[...], ...}
            JsonParser p = new JsonParser(trimmed);
            List<TargetBci> list = p.parseBreakpointsObject();
            return list.isEmpty() ? TargetSpec.EMPTY : new TargetSpec(list);
        }
        return parseCompactList(trimmed);
    }

    private static String normalizeClassName(String raw) {
        String s = raw.trim().replace('.', '/');
        while (s.startsWith("/")) {
            s = s.substring(1);
        }
        return s;
    }

    private static TargetSpec parseCompactList(String trimmed) {
        String[] tokens = trimmed.split(",");
        List<TargetBci> list = new ArrayList<>(tokens.length);
        for (String token : tokens) {
            String item = token.trim();
            if (item.isEmpty()) {
                continue;
            }
            int colon = item.lastIndexOf(':');
            if (colon <= 0 || colon >= item.length() - 1) {
                throw new IllegalArgumentException("Invalid TargetBci token (missing :ROLE): " + item);
            }
            String roleStr = item.substring(colon + 1).trim();
            Role role;
            try {
                role = Role.parse(roleStr);
            } catch (IllegalArgumentException e) {
                throw new IllegalArgumentException(
                        "Invalid TargetBci token (" + e.getMessage() + "): " + item, e);
            }
            String beforeRole = item.substring(0, colon);

            int at = beforeRole.lastIndexOf('@');
            if (at <= 0 || at >= beforeRole.length() - 1) {
                throw new IllegalArgumentException("Invalid TargetBci token (missing @bci): " + item);
            }
            int bci;
            try {
                bci = Integer.parseInt(beforeRole.substring(at + 1).trim());
            } catch (NumberFormatException e) {
                throw new IllegalArgumentException("Invalid TargetBci token (bci is not an integer): " + item, e);
            }
            String sig = beforeRole.substring(0, at);

            int firstHash = sig.indexOf('#');
            if (firstHash <= 0 || firstHash >= sig.length() - 1) {
                throw new IllegalArgumentException("Invalid TargetBci token (missing class#method): " + item);
            }
            String className = sig.substring(0, firstHash);
            String rest = sig.substring(firstHash + 1);
            int secondHash = rest.indexOf('#');
            String methodName;
            String methodDesc;
            // Descriptor separator: `Class#method#desc` (canonical) or `Class#method:desc`.
            int descColon = rest.indexOf(":(");
            if (secondHash >= 0) {
                methodName = rest.substring(0, secondHash);
                methodDesc = rest.substring(secondHash + 1);
            } else if (descColon > 0) {
                methodName = rest.substring(0, descColon);
                methodDesc = rest.substring(descColon + 1);
            } else {
                methodName = rest;
                methodDesc = "";
            }
            list.add(new TargetBci(className, methodName, methodDesc, bci, role));
        }
        return list.isEmpty() ? TargetSpec.EMPTY : new TargetSpec(list);
    }

    private static TargetSpec parseJsonArray(String json) {
        JsonParser p = new JsonParser(json);
        List<TargetBci> list = p.parseArray();
        return list.isEmpty() ? TargetSpec.EMPTY : new TargetSpec(list);
    }

    private static final class JsonParser {
        private final String s;
        private int pos;

        JsonParser(String s) {
            this.s = s;
            this.pos = 0;
        }

        List<TargetBci> parseArray() {
            skipWs();
            expect('[');
            skipWs();
            List<TargetBci> out = new ArrayList<>();
            if (peek() == ']') {
                pos++;
                return out;
            }
            while (true) {
                skipWs();
                try {
                    out.add(parseObject());
                } catch (IllegalArgumentException e) {
                    throw new IllegalArgumentException(
                            "Invalid TargetBci breakpoint #" + out.size() + ": " + e.getMessage(), e);
                }
                skipWs();
                char c = peek();
                if (c == ',') {
                    pos++;
                    skipWs();
                    if (peek() == ']') {
                        pos++;
                        break;
                    }
                } else if (c == ']') {
                    pos++;
                    break;
                } else {
                    throw new IllegalArgumentException("Expected ',' or ']' at pos " + pos);
                }
            }
            return out;
        }

        /** `{"breakpoints":[...], <other keys ignored>}`; a missing `breakpoints` key is an error. */
        List<TargetBci> parseBreakpointsObject() {
            skipWs();
            expect('{');
            skipWs();
            List<TargetBci> out = null;
            if (peek() == '}') {
                pos++;
            } else {
                while (true) {
                    skipWs();
                    String key = parseString();
                    skipWs();
                    expect(':');
                    skipWs();
                    if ("breakpoints".equals(key)) {
                        out = parseArray();
                    } else {
                        skipValue();
                    }
                    skipWs();
                    char c = peek();
                    if (c == ',') {
                        pos++;
                    } else if (c == '}') {
                        pos++;
                        break;
                    } else {
                        throw new IllegalArgumentException("Expected ',' or '}' at pos " + pos);
                    }
                }
            }
            if (out == null) {
                throw new IllegalArgumentException("TargetBci JSON object has no \"breakpoints\" array");
            }
            return out;
        }

        private TargetBci parseObject() {
            skipWs();
            expect('{');
            skipWs();
            String cls = null;
            String method = null;
            String desc = "";
            Integer bci = null;
            Role role = null;
            if (peek() == '}') {
                pos++;
                throw new IllegalArgumentException("Empty TargetBci JSON object");
            }
            while (true) {
                skipWs();
                String key = parseString();
                skipWs();
                expect(':');
                skipWs();
                switch (key) {
                    case "class":
                    case "className":
                    case "owner":
                        cls = parseString();
                        break;
                    case "method":
                    case "methodName":
                        method = parseString();
                        break;
                    case "desc":
                    case "methodDesc":
                    case "descriptor":
                        desc = parseStringOrNull();
                        if (desc == null) {
                            desc = "";
                        }
                        break;
                    case "bci":
                        bci = Integer.valueOf(parseIntOrStringInt());
                        break;
                    case "role":
                        if (peek() == '"') {
                            role = Role.parse(parseString());
                        } else {
                            int code = parseIntValue();
                            role = Role.fromCode(code);
                            if (role == null) {
                                throw new IllegalArgumentException("Invalid role code: " + code);
                            }
                        }
                        break;
                    default:
                        skipValue();
                        break;
                }
                skipWs();
                char c = peek();
                if (c == ',') {
                    pos++;
                    skipWs();
                    if (peek() == '}') {
                        pos++;
                        break;
                    }
                } else if (c == '}') {
                    pos++;
                    break;
                } else {
                    throw new IllegalArgumentException("Expected ',' or '}' at pos " + pos);
                }
            }
            if (bci == null) {
                throw new IllegalArgumentException("TargetBci JSON object missing 'bci'");
            }
            if (role == null) {
                throw new IllegalArgumentException("TargetBci JSON object missing 'role'");
            }
            return new TargetBci(cls, method, desc, bci.intValue(), role);
        }

        private String parseStringOrNull() {
            skipWs();
            if (s.startsWith("null", pos)) {
                pos += 4;
                return null;
            }
            return parseString();
        }

        private String parseString() {
            skipWs();
            expect('"');
            StringBuilder sb = new StringBuilder();
            while (pos < s.length()) {
                char c = s.charAt(pos++);
                if (c == '"') {
                    return sb.toString();
                }
                if (c == '\\') {
                    if (pos >= s.length()) {
                        throw new IllegalArgumentException("Unterminated escape in JSON string");
                    }
                    char esc = s.charAt(pos++);
                    switch (esc) {
                        case '"': sb.append('"'); break;
                        case '\\': sb.append('\\'); break;
                        case '/': sb.append('/'); break;
                        case 'b': sb.append('\b'); break;
                        case 'f': sb.append('\f'); break;
                        case 'n': sb.append('\n'); break;
                        case 'r': sb.append('\r'); break;
                        case 't': sb.append('\t'); break;
                        case 'u':
                            if (pos + 4 > s.length()) {
                                throw new IllegalArgumentException("Invalid unicode escape at pos " + pos);
                            }
                            int codePoint = Integer.parseInt(s.substring(pos, pos + 4), 16);
                            sb.append((char) codePoint);
                            pos += 4;
                            break;
                        default:
                            throw new IllegalArgumentException("Invalid JSON escape \\" + esc);
                    }
                } else {
                    sb.append(c);
                }
            }
            throw new IllegalArgumentException("Unterminated JSON string");
        }

        private int parseIntOrStringInt() {
            skipWs();
            if (peek() == '"') {
                return Integer.parseInt(parseString().trim());
            }
            return parseIntValue();
        }

        private int parseIntValue() {
            skipWs();
            int start = pos;
            if (pos < s.length() && (s.charAt(pos) == '-' || s.charAt(pos) == '+')) {
                pos++;
            }
            while (pos < s.length() && Character.isDigit(s.charAt(pos))) {
                pos++;
            }
            if (pos == start) {
                throw new IllegalArgumentException("Expected integer at pos " + pos);
            }
            return Integer.parseInt(s.substring(start, pos));
        }

        private void skipValue() {
            skipWs();
            if (pos >= s.length()) {
                throw new IllegalArgumentException("Unexpected end of JSON");
            }
            char c = s.charAt(pos);
            if (c == '"') {
                parseString();
            } else if (c == '{') {
                pos++;
                skipWs();
                if (peek() == '}') {
                    pos++;
                    return;
                }
                while (true) {
                    parseString();
                    skipWs();
                    expect(':');
                    skipValue();
                    skipWs();
                    char next = peek();
                    if (next == ',') {
                        pos++;
                    } else if (next == '}') {
                        pos++;
                        return;
                    } else {
                        throw new IllegalArgumentException("Malformed skipped JSON object at pos " + pos);
                    }
                }
            } else if (c == '[') {
                pos++;
                skipWs();
                if (peek() == ']') {
                    pos++;
                    return;
                }
                while (true) {
                    skipValue();
                    skipWs();
                    char next = peek();
                    if (next == ',') {
                        pos++;
                    } else if (next == ']') {
                        pos++;
                        return;
                    } else {
                        throw new IllegalArgumentException("Malformed skipped JSON array at pos " + pos);
                    }
                }
            } else {
                int start = pos;
                while (pos < s.length()) {
                    char ch = s.charAt(pos);
                    if (ch == ',' || ch == '}' || ch == ']' || Character.isWhitespace(ch)) {
                        break;
                    }
                    pos++;
                }
                if (pos == start) {
                    throw new IllegalArgumentException("Unexpected char '" + c + "' at pos " + pos);
                }
            }
        }

        private void skipWs() {
            while (pos < s.length() && Character.isWhitespace(s.charAt(pos))) {
                pos++;
            }
        }

        private char peek() {
            if (pos >= s.length()) {
                throw new IllegalArgumentException("Unexpected end of JSON at pos " + pos);
            }
            return s.charAt(pos);
        }

        private void expect(char expected) {
            char actual = peek();
            if (actual != expected) {
                throw new IllegalArgumentException(
                        "Expected '" + expected + "' but found '" + actual + "' at pos " + pos);
            }
            pos++;
        }
    }

    // Stateful per-session scheduling controller
    private static final int DEFAULT_PARK_BUDGET = 512;
    private static final int DEFAULT_RELEASE_HOLD_STEPS = 8;

    private final TargetSpec spec;
    private final long seed;
    private final int seedMode;
    private final int targetWindowOccurrence;

    private int parkedTid = -1;
    private int parkBudgetRemaining = 0;
    private int deferredConflictTid = -1;
    private int deferredParkBudgetRemaining = 0;
    private int preferredPeerTid = -1;
    private int releasePreferredTid = -1;
    private int releaseHoldSteps = 0;
    private int peerStepHoldTid = -1;
    private int peerStepHoldRemaining = 0;
    private int windowOccurrences = 0;
    private int conflictHits = 0;

    public RewindSurgicalStrategy(TargetSpec spec, long seed) {
        this.spec = spec != null ? spec : TargetSpec.EMPTY;
        this.seed = seed;
        this.seedMode = (int) Math.floorMod(seed, 3L);
        // seedMode 0: park on 1st occurrence, let peer execute 1 write step before victim resumes
        // seedMode 1: park on 1st occurrence, release victim immediately before peer's write executes
        // seedMode 2: skip 1st occurrence and park on 2nd occurrence (multi-iteration loop races)
        this.targetWindowOccurrence = (this.seedMode == 2) ? 1 : 0;
    }

    public TargetSpec getSpec() {
        return spec;
    }

    public long getSeed() {
        return seed;
    }

    public void onWindowOpenAfter(int tid, String siteKey, int runnableCount) {
        int occ = windowOccurrences++;
        if (runnableCount > 1 && parkedTid < 0 && occ >= targetWindowOccurrence) {
            parkedTid = tid;
            parkBudgetRemaining = DEFAULT_PARK_BUDGET;
            if (deferredConflictTid >= 0 && deferredConflictTid != tid) {
                preferredPeerTid = deferredConflictTid;
                deferredConflictTid = -1;
                deferredParkBudgetRemaining = 0;
            }
        } else if (deferredConflictTid >= 0 && occ >= targetWindowOccurrence) {
            deferredConflictTid = -1;
            deferredParkBudgetRemaining = 0;
        }
    }

    public void onConflictWrite(int tid, String siteKey) {
        onConflictWrite(tid, siteKey, 2);
    }

    public void onConflictWrite(int tid, String siteKey, int runnableCount) {
        conflictHits++;
        if (parkedTid >= 0 && parkedTid != tid) {
            int victim = parkedTid;
            parkedTid = -1;
            parkBudgetRemaining = 0;
            preferredPeerTid = -1;
            releasePreferredTid = victim;
            releaseHoldSteps = DEFAULT_RELEASE_HOLD_STEPS;
            if (seedMode == 1) {
                peerStepHoldTid = -1;
                peerStepHoldRemaining = 0;
            } else {
                peerStepHoldTid = tid;
                peerStepHoldRemaining = 1;
            }
        } else if (parkedTid < 0
                && windowOccurrences == 0
                && deferredConflictTid < 0
                && runnableCount > 1
                && seedMode != 1) {
            deferredConflictTid = tid;
            deferredParkBudgetRemaining = DEFAULT_PARK_BUDGET;
        }
    }

    public void onWindowCloseBefore(int tid, String siteKey) {
        if (parkedTid == tid) {
            parkedTid = -1;
            parkBudgetRemaining = 0;
            preferredPeerTid = -1;
        }
        if (deferredConflictTid == tid) {
            deferredConflictTid = -1;
            deferredParkBudgetRemaining = 0;
        }
        if (releasePreferredTid == tid) {
            releasePreferredTid = -1;
            releaseHoldSteps = 0;
        }
    }

    public int selectPreferredTid(int[] runnableTids, int activeTid) {
        if (runnableTids == null || runnableTids.length == 0) {
            return -1;
        }
        if (peerStepHoldRemaining > 0) {
            if (peerStepHoldTid >= 0 && containsTid(runnableTids, peerStepHoldTid)) {
                peerStepHoldRemaining--;
                return peerStepHoldTid;
            }
            peerStepHoldTid = -1;
            peerStepHoldRemaining = 0;
        }
        if (releaseHoldSteps > 0) {
            if (releasePreferredTid >= 0 && containsTid(runnableTids, releasePreferredTid)) {
                releaseHoldSteps--;
                return releasePreferredTid;
            }
            releasePreferredTid = -1;
            releaseHoldSteps = 0;
        }
        if (parkedTid >= 0) {
            int chosenPeer = -1;
            if (preferredPeerTid >= 0 && preferredPeerTid != parkedTid
                    && containsTid(runnableTids, preferredPeerTid)) {
                chosenPeer = preferredPeerTid;
                preferredPeerTid = -1;
            } else {
                chosenPeer = choosePeerExcluding(runnableTids, activeTid, parkedTid);
            }
            if (chosenPeer >= 0 && parkBudgetRemaining > 0) {
                parkBudgetRemaining--;
                return chosenPeer;
            }
            parkedTid = -1;
            parkBudgetRemaining = 0;
            preferredPeerTid = -1;
        }
        if (deferredConflictTid >= 0) {
            int chosenPeer = choosePeerExcluding(runnableTids, activeTid, deferredConflictTid);
            if (chosenPeer >= 0 && deferredParkBudgetRemaining > 0) {
                deferredParkBudgetRemaining--;
                return chosenPeer;
            }
            deferredConflictTid = -1;
            deferredParkBudgetRemaining = 0;
        }
        return -1;
    }

    private static int choosePeerExcluding(int[] runnableTids, int activeTid, int excludedTid) {
        if (activeTid != excludedTid && activeTid >= 0 && containsTid(runnableTids, activeTid)) {
            return activeTid;
        }
        for (int i = 0; i < runnableTids.length; i++) {
            if (runnableTids[i] != excludedTid) {
                return runnableTids[i];
            }
        }
        return -1;
    }

    private static boolean containsTid(int[] runnableTids, int target) {
        for (int i = 0; i < runnableTids.length; i++) {
            if (runnableTids[i] == target) {
                return true;
            }
        }
        return false;
    }

    public int getParkedTid() {
        return parkedTid;
    }

    public boolean isWindowActive() {
        return parkedTid >= 0;
    }

    public int getConflictHits() {
        return conflictHits;
    }

    public int getWindowOccurrences() {
        return windowOccurrences;
    }
}
