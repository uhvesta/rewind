package dev.rewind.rt;

import java.util.concurrent.ConcurrentHashMap;

/**
 * Fast compile-time source location propagation and zero-allocation loc string formatting.
 * Uses RewindThread's direct field on managed threads to avoid ThreadLocal and StackWalker overhead.
 */
public final class RewindLoc {

    private static final int MAX_CACHED_LINE = 4096;
    private static final int MAX_CACHE_KEYS = 2048;

    private static final ThreadLocal<String> FALLBACK_LOC = new ThreadLocal<>();
    private static final ConcurrentHashMap<String, String[]> FILE_LOC_CACHE = new ConcurrentHashMap<>();
    private static final ConcurrentHashMap<String, String[]> NORM_LOC_CACHE = new ConcurrentHashMap<>();
    private static final ConcurrentHashMap<String, OwnerEntry> OWNER_CACHE = new ConcurrentHashMap<>();

    private static final class OwnerEntry {
        final String sourceFile;
        final String prefix;
        final String[] lines;

        OwnerEntry(String sourceFile, String prefix, String[] lines) {
            this.sourceFile = sourceFile;
            this.prefix = prefix;
            this.lines = lines;
        }
    }

    private RewindLoc() {
    }

    public static void set(String loc) {
        Thread curr = Thread.currentThread();
        if (curr instanceof RewindThread) {
            ((RewindThread) curr).setCallLoc(loc);
        } else {
            FALLBACK_LOC.set(loc == null ? "" : loc);
        }
    }

    public static String peek() {
        Thread curr = Thread.currentThread();
        if (curr instanceof RewindThread) {
            String loc = ((RewindThread) curr).getCallLoc();
            return loc == null ? "" : loc;
        }
        String loc = FALLBACK_LOC.get();
        return loc == null ? "" : loc;
    }

    public static String consume() {
        Thread curr = Thread.currentThread();
        if (curr instanceof RewindThread) {
            RewindThread rt = (RewindThread) curr;
            String loc = rt.getCallLoc();
            rt.setCallLoc("");
            return loc == null ? "" : loc;
        }
        String loc = FALLBACK_LOC.get();
        if (loc != null) {
            FALLBACK_LOC.remove();
            return loc;
        }
        return "";
    }

    public static void clear() {
        Thread curr = Thread.currentThread();
        if (curr instanceof RewindThread) {
            ((RewindThread) curr).setCallLoc("");
        } else {
            FALLBACK_LOC.remove();
        }
    }

    public static String fileLoc(String sourceFile, int line) {
        if (sourceFile == null || sourceFile.isEmpty()) {
            return lookupOrFormat(FILE_LOC_CACHE, "", line);
        }
        return lookupOrFormat(FILE_LOC_CACHE, sourceFile, line);
    }

    public static String normalizeLoc(String owner, String sourceFile, int line) {
        if (sourceFile == null || sourceFile.isEmpty()) {
            return fileLoc(owner, line);
        }
        if (owner == null) {
            return fileLoc(sourceFile, line);
        }
        if (line >= 0 && line < MAX_CACHED_LINE) {
            OwnerEntry entry = OWNER_CACHE.get(owner);
            if (entry != null && entry.sourceFile.equals(sourceFile)) {
                String cached = entry.lines[line];
                if (cached != null) {
                    return cached;
                }
                String formatted = entry.prefix + ":" + line;
                entry.lines[line] = formatted;
                return formatted;
            }
            String prefix = buildNormalizedPrefix(owner, sourceFile);
            String[] lines = getOrCreateLineTable(NORM_LOC_CACHE, prefix);
            if (OWNER_CACHE.size() > MAX_CACHE_KEYS) {
                OWNER_CACHE.clear();
            }
            OWNER_CACHE.put(owner, new OwnerEntry(sourceFile, prefix, lines));
            String cached = lines[line];
            if (cached != null) {
                return cached;
            }
            String formatted = prefix + ":" + line;
            lines[line] = formatted;
            return formatted;
        }
        return buildNormalizedPrefix(owner, sourceFile) + ":" + line;
    }

    private static String buildNormalizedPrefix(String owner, String sourceFile) {
        int slash = owner.lastIndexOf('/');
        if (slash >= 0) {
            return owner.substring(0, slash + 1) + sourceFile;
        }
        return sourceFile;
    }

    private static String lookupOrFormat(ConcurrentHashMap<String, String[]> cache, String prefix, int line) {
        if (line < 0 || line >= MAX_CACHED_LINE) {
            return prefix + ":" + line;
        }
        String[] lines = getOrCreateLineTable(cache, prefix);
        String cached = lines[line];
        if (cached != null) {
            return cached;
        }
        String formatted = prefix + ":" + line;
        lines[line] = formatted;
        return formatted;
    }

    private static String[] getOrCreateLineTable(ConcurrentHashMap<String, String[]> cache, String prefix) {
        String[] lines = cache.get(prefix);
        if (lines == null) {
            if (cache.size() > MAX_CACHE_KEYS) {
                cache.clear();
            }
            String[] created = new String[MAX_CACHED_LINE];
            String[] existing = cache.putIfAbsent(prefix, created);
            lines = existing != null ? existing : created;
        }
        return lines;
    }
}
