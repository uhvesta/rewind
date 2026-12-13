package dev.rewind.rt;

import java.io.File;
import java.io.FilterInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.lang.reflect.Constructor;
import java.lang.reflect.Field;
import java.lang.reflect.InvocationHandler;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.lang.reflect.Proxy;
import java.net.UnknownHostException;
import java.nio.file.Path;
import java.security.cert.CertificateExpiredException;
import java.security.cert.CertificateNotYetValidException;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.Comparator;
import java.util.HashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Objects;
import java.util.TimeZone;
import java.util.concurrent.atomic.AtomicLong;

/**
 * Opt-in runtime shims for non-deterministic execution order, SQL row ordering,
 * filesystem case-mismatch detection, and boundary chaos (timezone, locale, FS, DNS,
 * certificate expiry, and wire-frame record/replay).
 *
 * <p>Direct imports are restricted to {@code java.base} for BootstrapClassLoader safety.
 */
public final class RewindNonDexShims {

    public static final String[] TZ_CHAOS_PRESETS = {
        "America/Los_Angeles",
        "Asia/Kolkata",
        "Pacific/Kiritimati"
    };

    public static final String[] LOCALE_CHAOS_PRESETS = {
        "tr-TR",
        "de-DE"
    };

    private static final long SEED_CLASS_MEMBERS = 0x4E444558434D454DL;
    private static final long SEED_DIR_ENTRIES = 0x4E44455844495253L;
    private static final long SEED_SERVICE_PROVIDERS = 0x4E44455853504953L;
    private static final long SEED_SQL_ROWS = 0x53514C524F575348L;
    private static final long SEED_TZ_CHAOS = 0x545A4348414F5300L;
    private static final long SEED_LOCALE_CHAOS = 0x4C4F434348414F53L;
    private static final long SEED_FS_READ = 0x4653524541440000L;
    private static final long SEED_FS_WRITE = 0x4653575249544500L;
    private static final long GOLDEN_GAMMA = 0x9E3779B97F4A7C15L;
    private static final long MILLIS_PER_DAY = 86_400_000L;

    private static final Object FS_FINDINGS_LOCK = new Object();
    private static final List<FsCaseMismatchFinding> FS_FINDINGS =
            new ArrayList<FsCaseMismatchFinding>();

    private static final Object NET_REPLAY_LOCK = new Object();
    private static final Map<NetReplayKey, ArrayDeque<byte[]>> NET_REPLAY_QUEUES =
            new HashMap<NetReplayKey, ArrayDeque<byte[]>>();

    private RewindNonDexShims() {
    }

    // -------------------------------------------------------------------------
    // 1. Opt-in flag gating
    // -------------------------------------------------------------------------

    public static boolean isNonDexShuffleEnabled() {
        return Boolean.getBoolean("rewind.nonDexShuffle")
                || Boolean.getBoolean("rewind.collectionShuffle");
    }

    public static boolean isSqlRowShuffleEnabled() {
        return Boolean.getBoolean("rewind.sqlRowShuffle");
    }

    public static boolean isDetectFsCaseMismatchEnabled() {
        return Boolean.getBoolean("rewind.detectFsCaseMismatch");
    }

    public static boolean isTzChaosEnabled() {
        return Boolean.getBoolean("rewind.tzChaos");
    }

    public static boolean isLocaleChaosEnabled() {
        return Boolean.getBoolean("rewind.localeChaos");
    }

    public static boolean isFsChaosEnabled() {
        return Boolean.getBoolean("rewind.fsChaos");
    }

    public static boolean isDnsChaosEnabled() {
        return Boolean.getBoolean("rewind.dnsChaos");
    }

    public static boolean isCertExpiryChaosEnabled() {
        return Boolean.getBoolean("rewind.certExpiryChaos");
    }

    public static boolean isNetRecordEnabled() {
        return Boolean.getBoolean("rewind.netRecord");
    }

    public static boolean isNetReplayEnabled() {
        return Boolean.getBoolean("rewind.netReplay");
    }

    public static void resetForTest() {
        clearFsCaseMismatchFindings();
        synchronized (NET_REPLAY_LOCK) {
            NET_REPLAY_QUEUES.clear();
        }
    }

    // -------------------------------------------------------------------------
    // 2. Deterministic seeded shuffling
    // -------------------------------------------------------------------------

    public static <T> T[] shuffleClassMembers(T[] members, long seed) {
        if (members == null || members.length <= 1) {
            return members;
        }
        T[] copy = Arrays.copyOf(members, members.length);
        Arrays.sort(copy, new Comparator<T>() {
            @Override
            public int compare(T a, T b) {
                int cmp = canonicalMemberKey(a).compareTo(canonicalMemberKey(b));
                if (cmp != 0) {
                    return cmp;
                }
                return canonicalMemberTieBreaker(a).compareTo(canonicalMemberTieBreaker(b));
            }
        });
        fisherYatesArray(copy, new SplitMix64(seed ^ SEED_CLASS_MEMBERS));
        return copy;
    }

    public static <T> T[] maybeShuffleClassMembers(T[] members, long seed) {
        if (!isNonDexShuffleEnabled()) {
            return members;
        }
        return shuffleClassMembers(members, seed);
    }

    public static List<Path> shuffleDirectoryEntries(List<Path> entries, long seed) {
        if (entries == null) {
            return null;
        }
        List<Path> copy = new ArrayList<Path>(entries);
        if (copy.size() <= 1) {
            return copy;
        }
        Collections.sort(copy, new Comparator<Path>() {
            @Override
            public int compare(Path a, Path b) {
                String ka = a == null ? "" : a.toString();
                String kb = b == null ? "" : b.toString();
                return ka.compareTo(kb);
            }
        });
        fisherYatesList(copy, new SplitMix64(seed ^ SEED_DIR_ENTRIES));
        return copy;
    }

    public static List<Path> maybeShuffleDirectoryEntries(List<Path> entries, long seed) {
        if (!isNonDexShuffleEnabled()) {
            return entries;
        }
        return shuffleDirectoryEntries(entries, seed);
    }

    public static <T> List<T> shuffleServiceProviders(List<T> providers, long seed) {
        if (providers == null) {
            return null;
        }
        List<T> copy = new ArrayList<T>(providers);
        if (copy.size() <= 1) {
            return copy;
        }
        Collections.sort(copy, new Comparator<T>() {
            @Override
            public int compare(T a, T b) {
                String ka = a == null ? "" : a.getClass().getName();
                String kb = b == null ? "" : b.getClass().getName();
                int cmp = ka.compareTo(kb);
                if (cmp != 0) {
                    return cmp;
                }
                return String.valueOf(a).compareTo(String.valueOf(b));
            }
        });
        fisherYatesList(copy, new SplitMix64(seed ^ SEED_SERVICE_PROVIDERS));
        return copy;
    }

    public static <T> List<T> maybeShuffleServiceProviders(List<T> providers, long seed) {
        if (!isNonDexShuffleEnabled()) {
            return providers;
        }
        return shuffleServiceProviders(providers, seed);
    }

    private static String canonicalMemberKey(Object member) {
        if (member == null) {
            return "";
        }
        if (member instanceof Method) {
            Method m = (Method) member;
            return m.getName() + "(" + joinParamTypes(m.getParameterTypes()) + ")";
        }
        if (member instanceof Constructor<?>) {
            Constructor<?> c = (Constructor<?>) member;
            return joinParamTypes(c.getParameterTypes());
        }
        if (member instanceof Field) {
            Field f = (Field) member;
            return f.getName();
        }
        return String.valueOf(member);
    }

    private static String canonicalMemberTieBreaker(Object member) {
        if (member == null) {
            return "";
        }
        if (member instanceof Method) {
            Method m = (Method) member;
            return m.getReturnType().getName() + "@" + m.getDeclaringClass().getName();
        }
        if (member instanceof Constructor<?>) {
            Constructor<?> c = (Constructor<?>) member;
            return c.getDeclaringClass().getName();
        }
        if (member instanceof Field) {
            Field f = (Field) member;
            return f.getType().getName() + "@" + f.getDeclaringClass().getName();
        }
        return String.valueOf(member);
    }

    private static String joinParamTypes(Class<?>[] paramTypes) {
        if (paramTypes == null || paramTypes.length == 0) {
            return "";
        }
        StringBuilder sb = new StringBuilder();
        for (int i = 0; i < paramTypes.length; i++) {
            if (i > 0) {
                sb.append(',');
            }
            sb.append(paramTypes[i] != null ? paramTypes[i].getName() : "null");
        }
        return sb.toString();
    }

    private static <T> void fisherYatesArray(T[] array, SplitMix64 rng) {
        for (int i = array.length - 1; i > 0; i--) {
            int j = rng.nextIntBound(i + 1);
            T tmp = array[i];
            array[i] = array[j];
            array[j] = tmp;
        }
    }

    private static <T> void fisherYatesList(List<T> list, SplitMix64 rng) {
        for (int i = list.size() - 1; i > 0; i--) {
            int j = rng.nextIntBound(i + 1);
            T tmp = list.get(i);
            list.set(i, list.get(j));
            list.set(j, tmp);
        }
    }

    // -------------------------------------------------------------------------
    // 3. SQL row shuffle (--sql-row-shuffle)
    // -------------------------------------------------------------------------

    public static boolean isUnorderedSelect(String sql) {
        if (sql == null) {
            return false;
        }
        List<String> topLevelTokens = scanTopLevelSqlTokens(sql);
        if (topLevelTokens == null || topLevelTokens.isEmpty()) {
            return false;
        }
        String first = topLevelTokens.get(0);
        if ("WITH".equals(first)) {
            boolean hasTopLevelSelect = false;
            for (int i = 1; i < topLevelTokens.size(); i++) {
                String tok = topLevelTokens.get(i);
                if ("SELECT".equals(tok)) {
                    hasTopLevelSelect = true;
                } else if ("INSERT".equals(tok)
                        || "UPDATE".equals(tok)
                        || "DELETE".equals(tok)
                        || "MERGE".equals(tok)
                        || "CREATE".equals(tok)
                        || "ALTER".equals(tok)
                        || "DROP".equals(tok)
                        || "REPLACE".equals(tok)) {
                    return false;
                }
            }
            if (!hasTopLevelSelect) {
                return false;
            }
        } else if (!"SELECT".equals(first)) {
            return false;
        }

        for (int i = 0; i < topLevelTokens.size() - 1; i++) {
            if ("ORDER".equals(topLevelTokens.get(i))
                    && "BY".equals(topLevelTokens.get(i + 1))) {
                return false;
            }
        }
        return true;
    }

    /**
     * Scans SQL while stripping comments, string literals, and quoted/backtick identifiers,
     * emitting tokens at parenthesis depth 0 and {@code "()"} placeholders for parenthesized
     * groups. Returns {@code null} if multiple non-empty semicolon-separated statements exist.
     */
    private static List<String> scanTopLevelSqlTokens(String sql) {
        List<String> tokens = new ArrayList<String>();
        int len = sql.length();
        int depth = 0;
        boolean seenSemicolon = false;
        int i = 0;
        while (i < len) {
            char c = sql.charAt(i);
            if (Character.isWhitespace(c)) {
                i++;
                continue;
            }
            // Line comment: -- ...\n
            if (c == '-' && i + 1 < len && sql.charAt(i + 1) == '-') {
                i += 2;
                while (i < len && sql.charAt(i) != '\n') {
                    i++;
                }
                continue;
            }
            // Block comment: /* ... */
            if (c == '/' && i + 1 < len && sql.charAt(i + 1) == '*') {
                i += 2;
                while (i + 1 < len && !(sql.charAt(i) == '*' && sql.charAt(i + 1) == '/')) {
                    i++;
                }
                i = Math.min(len, i + 2);
                continue;
            }
            // Single-quoted string literal ('...' with '' escapes)
            if (c == '\'') {
                if (seenSemicolon) {
                    return null;
                }
                i = skipQuoted(sql, i + 1, '\'');
                if (depth == 0) {
                    tokens.add("<LIT>");
                }
                continue;
            }
            // Double-quoted identifier ("..." with "" escapes)
            if (c == '"') {
                if (seenSemicolon) {
                    return null;
                }
                i = skipQuoted(sql, i + 1, '"');
                if (depth == 0) {
                    tokens.add("<IDENT>");
                }
                continue;
            }
            // Backtick-quoted identifier (`...` with `` escapes)
            if (c == '`') {
                if (seenSemicolon) {
                    return null;
                }
                i = skipQuoted(sql, i + 1, '`');
                if (depth == 0) {
                    tokens.add("<IDENT>");
                }
                continue;
            }
            if (c == '(') {
                if (seenSemicolon) {
                    return null;
                }
                if (depth == 0) {
                    tokens.add("()");
                }
                depth++;
                i++;
                continue;
            }
            if (c == ')') {
                if (seenSemicolon) {
                    return null;
                }
                if (depth > 0) {
                    depth--;
                }
                i++;
                continue;
            }
            if (c == ';' && depth == 0) {
                seenSemicolon = true;
                i++;
                continue;
            }
            if (seenSemicolon) {
                return null;
            }
            if (isWordStart(c)) {
                int start = i;
                i++;
                while (i < len && isWordPart(sql.charAt(i))) {
                    i++;
                }
                if (depth == 0) {
                    tokens.add(sql.substring(start, i).toUpperCase(Locale.ROOT));
                }
                continue;
            }
            if (depth == 0) {
                tokens.add(String.valueOf(c));
            }
            i++;
        }
        return tokens;
    }

    private static int skipQuoted(String sql, int start, char quote) {
        int len = sql.length();
        int i = start;
        while (i < len) {
            if (sql.charAt(i) == quote) {
                if (i + 1 < len && sql.charAt(i + 1) == quote) {
                    i += 2;
                    continue;
                }
                return i + 1;
            }
            i++;
        }
        return len;
    }

    private static boolean isWordStart(char c) {
        return Character.isLetter(c) || c == '_';
    }

    private static boolean isWordPart(char c) {
        return Character.isLetterOrDigit(c) || c == '_' || c == '$';
    }

    public static <T> List<T> shuffleSqlRows(String sql, List<T> rows, long seed) {
        if (rows == null) {
            return null;
        }
        List<T> copy = new ArrayList<T>(rows);
        if (copy.size() <= 1 || !isUnorderedSelect(sql)) {
            return copy;
        }
        long sqlSeed = seed ^ SEED_SQL_ROWS ^ (sql.hashCode() & 0xFFFFFFFFL);
        fisherYatesList(copy, new SplitMix64(sqlSeed));
        return copy;
    }

    public static Object wrapJdbcResultSet(String sql, Object resultSet, long seed) {
        if (resultSet == null || !isUnorderedSelect(sql)) {
            return resultSet;
        }
        try {
            ClassLoader cl = resultSet.getClass().getClassLoader();
            Class<?> rsClass;
            try {
                rsClass = Class.forName("java.sql.ResultSet", false, cl);
            } catch (ClassNotFoundException e) {
                rsClass = Class.forName(
                        "java.sql.ResultSet",
                        false,
                        Thread.currentThread().getContextClassLoader());
            }
            if (!rsClass.isInstance(resultSet)) {
                return resultSet;
            }
            ClassLoader sqlCl = rsClass.getClassLoader();
            Class<?> rsmdClass = Class.forName("java.sql.ResultSetMetaData", false, sqlCl);
            Class<?> sqlExClass = Class.forName("java.sql.SQLException", false, sqlCl);

            Object metaData = rsClass.getMethod("getMetaData").invoke(resultSet);
            if (metaData == null) {
                return resultSet;
            }
            int colCount = ((Number) rsmdClass.getMethod("getColumnCount").invoke(metaData))
                    .intValue();
            Method getColumnLabel = rsmdClass.getMethod("getColumnLabel", int.class);
            Method getColumnName = rsmdClass.getMethod("getColumnName", int.class);

            String[] labels = new String[colCount];
            String[] names = new String[colCount];
            for (int i = 0; i < colCount; i++) {
                Integer colIdx = Integer.valueOf(i + 1);
                Object lbl = getColumnLabel.invoke(metaData, colIdx);
                Object nm = getColumnName.invoke(metaData, colIdx);
                labels[i] = lbl != null ? String.valueOf(lbl) : "";
                names[i] = nm != null ? String.valueOf(nm) : "";
            }

            Map<String, Integer> colIndexMap = new HashMap<String, Integer>();
            for (int i = 0; i < colCount; i++) {
                if (!labels[i].isEmpty()) {
                    String key = labels[i].toLowerCase(Locale.ROOT);
                    if (!colIndexMap.containsKey(key)) {
                        colIndexMap.put(key, Integer.valueOf(i + 1));
                    }
                }
            }
            for (int i = 0; i < colCount; i++) {
                if (!names[i].isEmpty()) {
                    String key = names[i].toLowerCase(Locale.ROOT);
                    if (!colIndexMap.containsKey(key)) {
                        colIndexMap.put(key, Integer.valueOf(i + 1));
                    }
                }
            }

            Method nextMethod = rsClass.getMethod("next");
            Method getObjectMethod = rsClass.getMethod("getObject", int.class);
            List<Object[]> rows = new ArrayList<Object[]>();
            while (Boolean.TRUE.equals(nextMethod.invoke(resultSet))) {
                Object[] row = new Object[colCount];
                for (int i = 1; i <= colCount; i++) {
                    row[i - 1] = getObjectMethod.invoke(resultSet, Integer.valueOf(i));
                }
                rows.add(row);
            }

            List<Object[]> shuffledRows = shuffleSqlRows(sql, rows, seed);
            return Proxy.newProxyInstance(
                    sqlCl,
                    new Class<?>[] { rsClass },
                    new ShuffledResultSetHandler(
                            resultSet,
                            metaData,
                            colCount,
                            colIndexMap,
                            shuffledRows,
                            sqlExClass));
        } catch (ReflectiveOperationException e) {
            return resultSet;
        }
    }

    public static Object maybeWrapJdbcResultSet(String sql, Object resultSet, long seed) {
        if (!isSqlRowShuffleEnabled()) {
            return resultSet;
        }
        return wrapJdbcResultSet(sql, resultSet, seed);
    }

    private static final class ShuffledResultSetHandler implements InvocationHandler {
        private final Object delegate;
        private final Object metaData;
        private final int colCount;
        private final Map<String, Integer> colIndexMap;
        private final List<Object[]> rows;
        private final Class<?> sqlExceptionClass;
        private int cursor = -1;
        private boolean lastWasNull = false;
        private boolean closed = false;

        ShuffledResultSetHandler(
                Object delegate,
                Object metaData,
                int colCount,
                Map<String, Integer> colIndexMap,
                List<Object[]> rows,
                Class<?> sqlExceptionClass) {
            this.delegate = delegate;
            this.metaData = metaData;
            this.colCount = colCount;
            this.colIndexMap = colIndexMap;
            this.rows = rows;
            this.sqlExceptionClass = sqlExceptionClass;
        }

        @Override
        public Object invoke(Object proxy, Method method, Object[] args) throws Throwable {
            String name = method.getName();
            Class<?>[] params = method.getParameterTypes();

            if (method.getDeclaringClass() == Object.class) {
                if ("equals".equals(name) && params.length == 1) {
                    return Boolean.valueOf(proxy == args[0]);
                }
                if ("hashCode".equals(name) && params.length == 0) {
                    return Integer.valueOf(System.identityHashCode(proxy));
                }
                if ("toString".equals(name) && params.length == 0) {
                    return "RewindShuffledResultSet(rows=" + rows.size() + ", cursor=" + cursor + ")";
                }
            }

            if ("close".equals(name) && params.length == 0) {
                closed = true;
                return invokeDelegate(method, args);
            }
            if ("isClosed".equals(name) && params.length == 0) {
                return Boolean.valueOf(closed);
            }
            if ("unwrap".equals(name) && params.length == 1) {
                Class<?> iface = (Class<?>) args[0];
                if (iface != null && iface.isInstance(proxy)) {
                    return proxy;
                }
                return invokeDelegate(method, args);
            }
            if ("isWrapperFor".equals(name) && params.length == 1) {
                Class<?> iface = (Class<?>) args[0];
                if (iface != null && iface.isInstance(proxy)) {
                    return Boolean.TRUE;
                }
                return invokeDelegate(method, args);
            }

            if ("next".equals(name) && params.length == 0) {
                ensureOpen();
                if (cursor < rows.size()) {
                    cursor++;
                }
                lastWasNull = false;
                return Boolean.valueOf(cursor >= 0 && cursor < rows.size());
            }
            if ("previous".equals(name) && params.length == 0) {
                ensureOpen();
                if (cursor >= 0) {
                    cursor--;
                }
                lastWasNull = false;
                return Boolean.valueOf(cursor >= 0 && cursor < rows.size());
            }
            if ("beforeFirst".equals(name) && params.length == 0) {
                ensureOpen();
                cursor = -1;
                lastWasNull = false;
                return null;
            }
            if ("afterLast".equals(name) && params.length == 0) {
                ensureOpen();
                cursor = rows.size();
                lastWasNull = false;
                return null;
            }
            if ("first".equals(name) && params.length == 0) {
                ensureOpen();
                lastWasNull = false;
                if (rows.isEmpty()) {
                    cursor = -1;
                    return Boolean.FALSE;
                }
                cursor = 0;
                return Boolean.TRUE;
            }
            if ("last".equals(name) && params.length == 0) {
                ensureOpen();
                lastWasNull = false;
                if (rows.isEmpty()) {
                    cursor = 0;
                    return Boolean.FALSE;
                }
                cursor = rows.size() - 1;
                return Boolean.TRUE;
            }
            if ("absolute".equals(name) && params.length == 1 && params[0] == int.class) {
                ensureOpen();
                int target = ((Integer) args[0]).intValue();
                lastWasNull = false;
                if (target == 0) {
                    cursor = -1;
                    return Boolean.FALSE;
                }
                int idx = target > 0 ? target - 1 : rows.size() + target;
                if (idx < 0) {
                    cursor = -1;
                    return Boolean.FALSE;
                }
                if (idx >= rows.size()) {
                    cursor = rows.size();
                    return Boolean.FALSE;
                }
                cursor = idx;
                return Boolean.TRUE;
            }
            if ("relative".equals(name) && params.length == 1 && params[0] == int.class) {
                ensureOpen();
                int delta = ((Integer) args[0]).intValue();
                lastWasNull = false;
                int idx = cursor + delta;
                if (idx < 0) {
                    cursor = -1;
                    return Boolean.FALSE;
                }
                if (idx >= rows.size()) {
                    cursor = rows.size();
                    return Boolean.FALSE;
                }
                cursor = idx;
                return Boolean.valueOf(!rows.isEmpty());
            }
            if ("isBeforeFirst".equals(name) && params.length == 0) {
                ensureOpen();
                return Boolean.valueOf(!rows.isEmpty() && cursor < 0);
            }
            if ("isAfterLast".equals(name) && params.length == 0) {
                ensureOpen();
                return Boolean.valueOf(!rows.isEmpty() && cursor >= rows.size());
            }
            if ("isFirst".equals(name) && params.length == 0) {
                ensureOpen();
                return Boolean.valueOf(!rows.isEmpty() && cursor == 0);
            }
            if ("isLast".equals(name) && params.length == 0) {
                ensureOpen();
                return Boolean.valueOf(!rows.isEmpty() && cursor == rows.size() - 1);
            }
            if ("getRow".equals(name) && params.length == 0) {
                ensureOpen();
                int rowNum = (cursor >= 0 && cursor < rows.size()) ? (cursor + 1) : 0;
                return Integer.valueOf(rowNum);
            }
            if ("wasNull".equals(name) && params.length == 0) {
                ensureOpen();
                return Boolean.valueOf(lastWasNull);
            }
            if ("getMetaData".equals(name) && params.length == 0) {
                ensureOpen();
                return metaData;
            }
            if ("findColumn".equals(name) && params.length == 1 && params[0] == String.class) {
                ensureOpen();
                return Integer.valueOf(resolveColumn((String) args[0]));
            }

            if (params.length >= 1 && (params[0] == int.class || params[0] == String.class)) {
                if ("getObject".equals(name)) {
                    ensureOpen();
                    int col = resolveColumnArg(params[0], args[0]);
                    Object val = readColumn(col);
                    if (params.length == 2 && params[1] == Class.class && val != null) {
                        Class<?> targetType = (Class<?>) args[1];
                        return targetType.cast(val);
                    }
                    return val;
                }
                if ("getString".equals(name) && params.length == 1) {
                    ensureOpen();
                    Object val = readColumn(resolveColumnArg(params[0], args[0]));
                    return val == null ? null : String.valueOf(val);
                }
                if ("getInt".equals(name) && params.length == 1) {
                    ensureOpen();
                    Object val = readColumn(resolveColumnArg(params[0], args[0]));
                    return Integer.valueOf(asInt(val));
                }
                if ("getLong".equals(name) && params.length == 1) {
                    ensureOpen();
                    Object val = readColumn(resolveColumnArg(params[0], args[0]));
                    return Long.valueOf(asLong(val));
                }
                if ("getDouble".equals(name) && params.length == 1) {
                    ensureOpen();
                    Object val = readColumn(resolveColumnArg(params[0], args[0]));
                    return Double.valueOf(asDouble(val));
                }
                if ("getFloat".equals(name) && params.length == 1) {
                    ensureOpen();
                    Object val = readColumn(resolveColumnArg(params[0], args[0]));
                    return Float.valueOf((float) asDouble(val));
                }
                if ("getShort".equals(name) && params.length == 1) {
                    ensureOpen();
                    Object val = readColumn(resolveColumnArg(params[0], args[0]));
                    return Short.valueOf((short) asInt(val));
                }
                if ("getByte".equals(name) && params.length == 1) {
                    ensureOpen();
                    Object val = readColumn(resolveColumnArg(params[0], args[0]));
                    return Byte.valueOf((byte) asInt(val));
                }
                if ("getBoolean".equals(name) && params.length == 1) {
                    ensureOpen();
                    Object val = readColumn(resolveColumnArg(params[0], args[0]));
                    return Boolean.valueOf(asBoolean(val));
                }
            }

            return invokeDelegate(method, args);
        }

        private Object invokeDelegate(Method method, Object[] args) throws Throwable {
            try {
                return method.invoke(delegate, args);
            } catch (InvocationTargetException e) {
                throw e.getTargetException();
            }
        }

        private void ensureOpen() throws Throwable {
            if (closed) {
                throw newSqlException("ResultSet is closed");
            }
        }

        private int resolveColumnArg(Class<?> paramType, Object arg) throws Throwable {
            if (paramType == int.class) {
                return ((Integer) arg).intValue();
            }
            return resolveColumn((String) arg);
        }

        private int resolveColumn(String label) throws Throwable {
            if (label != null) {
                Integer idx = colIndexMap.get(label.toLowerCase(Locale.ROOT));
                if (idx != null) {
                    return idx.intValue();
                }
            }
            throw newSqlException("Column not found: " + label);
        }

        private Object readColumn(int columnIndex) throws Throwable {
            if (cursor < 0 || cursor >= rows.size()) {
                throw newSqlException("ResultSet cursor is not on a valid row");
            }
            if (columnIndex < 1 || columnIndex > colCount) {
                throw newSqlException("Column index out of range: " + columnIndex);
            }
            Object val = rows.get(cursor)[columnIndex - 1];
            lastWasNull = (val == null);
            return val;
        }

        private Throwable newSqlException(String message) {
            try {
                return (Throwable) sqlExceptionClass
                        .getConstructor(String.class)
                        .newInstance(message);
            } catch (ReflectiveOperationException e) {
                return new IllegalStateException(message, e);
            }
        }

        private static int asInt(Object val) {
            if (val == null) {
                return 0;
            }
            if (val instanceof Number) {
                return ((Number) val).intValue();
            }
            if (val instanceof Boolean) {
                return ((Boolean) val).booleanValue() ? 1 : 0;
            }
            return Integer.parseInt(val.toString().trim());
        }

        private static long asLong(Object val) {
            if (val == null) {
                return 0L;
            }
            if (val instanceof Number) {
                return ((Number) val).longValue();
            }
            if (val instanceof Boolean) {
                return ((Boolean) val).booleanValue() ? 1L : 0L;
            }
            return Long.parseLong(val.toString().trim());
        }

        private static double asDouble(Object val) {
            if (val == null) {
                return 0.0d;
            }
            if (val instanceof Number) {
                return ((Number) val).doubleValue();
            }
            return Double.parseDouble(val.toString().trim());
        }

        private static boolean asBoolean(Object val) {
            if (val == null) {
                return false;
            }
            if (val instanceof Boolean) {
                return ((Boolean) val).booleanValue();
            }
            if (val instanceof Number) {
                return ((Number) val).longValue() != 0L;
            }
            String s = val.toString().trim();
            return "true".equalsIgnoreCase(s)
                    || "1".equals(s)
                    || "t".equalsIgnoreCase(s)
                    || "y".equalsIgnoreCase(s)
                    || "yes".equalsIgnoreCase(s);
        }
    }

    // -------------------------------------------------------------------------
    // 4. Filesystem case-mismatch detection (--detect-fs-case-mismatch)
    // -------------------------------------------------------------------------

    public static final class FsCaseMismatchFinding {
        public final String requestedPath;
        public final String canonicalPath;
        public final String requestedName;
        public final String canonicalName;

        public FsCaseMismatchFinding(
                String requestedPath,
                String canonicalPath,
                String requestedName,
                String canonicalName) {
            this.requestedPath = requestedPath;
            this.canonicalPath = canonicalPath;
            this.requestedName = requestedName;
            this.canonicalName = canonicalName;
        }

        @Override
        public boolean equals(Object o) {
            if (this == o) {
                return true;
            }
            if (!(o instanceof FsCaseMismatchFinding)) {
                return false;
            }
            FsCaseMismatchFinding that = (FsCaseMismatchFinding) o;
            return Objects.equals(requestedPath, that.requestedPath)
                    && Objects.equals(canonicalPath, that.canonicalPath)
                    && Objects.equals(requestedName, that.requestedName)
                    && Objects.equals(canonicalName, that.canonicalName);
        }

        @Override
        public int hashCode() {
            return Objects.hash(requestedPath, canonicalPath, requestedName, canonicalName);
        }

        @Override
        public String toString() {
            return "FsCaseMismatchFinding{"
                    + "requestedPath='" + requestedPath + '\''
                    + ", canonicalPath='" + canonicalPath + '\''
                    + ", requestedName='" + requestedName + '\''
                    + ", canonicalName='" + canonicalName + '\''
                    + '}';
        }
    }

    public static FsCaseMismatchFinding checkFsCaseMismatch(File file) {
        if (file == null || !file.exists()) {
            return null;
        }
        String reqName = file.getName();
        if (reqName.isEmpty()) {
            return null;
        }
        try {
            File canonical = file.getCanonicalFile();
            String canonName = canonical.getName();
            if (reqName.equalsIgnoreCase(canonName) && !reqName.equals(canonName)) {
                FsCaseMismatchFinding finding = new FsCaseMismatchFinding(
                        file.getPath(),
                        canonical.getPath(),
                        reqName,
                        canonName);
                synchronized (FS_FINDINGS_LOCK) {
                    FS_FINDINGS.add(finding);
                }
                return finding;
            }
        } catch (IOException ignored) {
            return null;
        }
        return null;
    }

    public static FsCaseMismatchFinding checkFsCaseMismatch(Path path) {
        return path == null ? null : checkFsCaseMismatch(path.toFile());
    }

    public static FsCaseMismatchFinding maybeCheckFsCaseMismatch(File file) {
        if (!isDetectFsCaseMismatchEnabled()) {
            return null;
        }
        return checkFsCaseMismatch(file);
    }

    public static List<FsCaseMismatchFinding> getFsCaseMismatchFindings() {
        synchronized (FS_FINDINGS_LOCK) {
            return new ArrayList<FsCaseMismatchFinding>(FS_FINDINGS);
        }
    }

    public static void clearFsCaseMismatchFindings() {
        synchronized (FS_FINDINGS_LOCK) {
            FS_FINDINGS.clear();
        }
    }

    // -------------------------------------------------------------------------
    // 5. Opt-in boundary chaos helpers
    // -------------------------------------------------------------------------

    public static TimeZone selectChaosTimeZone(long seed) {
        SplitMix64 rng = new SplitMix64(seed ^ SEED_TZ_CHAOS);
        int idx = rng.nextIntBound(TZ_CHAOS_PRESETS.length);
        return TimeZone.getTimeZone(TZ_CHAOS_PRESETS[idx]);
    }

    public static TimeZone applyTimeZoneChaos(long seed) {
        TimeZone previous = TimeZone.getDefault();
        TimeZone.setDefault(selectChaosTimeZone(seed));
        return previous;
    }

    public static void restoreTimeZone(TimeZone previous) {
        if (previous != null) {
            TimeZone.setDefault(previous);
        }
    }

    public static Locale selectChaosLocale(long seed) {
        SplitMix64 rng = new SplitMix64(seed ^ SEED_LOCALE_CHAOS);
        int idx = rng.nextIntBound(LOCALE_CHAOS_PRESETS.length);
        return Locale.forLanguageTag(LOCALE_CHAOS_PRESETS[idx]);
    }

    public static Locale applyLocaleChaos(long seed) {
        Locale previous = Locale.getDefault();
        Locale.setDefault(selectChaosLocale(seed));
        return previous;
    }

    public static void restoreLocale(Locale previous) {
        if (previous != null) {
            Locale.setDefault(previous);
        }
    }

    public static int shortReadLength(int requestedLen, long seed, long opIndex) {
        if (requestedLen <= 1) {
            return requestedLen;
        }
        SplitMix64 rng = new SplitMix64(seed ^ SEED_FS_READ ^ (opIndex * GOLDEN_GAMMA));
        return 1 + rng.nextIntBound(requestedLen);
    }

    public static int shortWriteChunkLength(int requestedLen, long seed, long opIndex) {
        if (requestedLen <= 1) {
            return requestedLen;
        }
        SplitMix64 rng = new SplitMix64(seed ^ SEED_FS_WRITE ^ (opIndex * GOLDEN_GAMMA));
        return 1 + rng.nextIntBound(requestedLen);
    }

    public static InputStream wrapInputStreamForShortReads(InputStream in, long seed) {
        if (in == null) {
            return null;
        }
        return new ShortReadInputStream(in, seed);
    }

    private static final class ShortReadInputStream extends FilterInputStream {
        private final long seed;
        private final AtomicLong opIndex = new AtomicLong(0L);

        ShortReadInputStream(InputStream in, long seed) {
            super(in);
            this.seed = seed;
        }

        @Override
        public int read(byte[] b) throws IOException {
            return read(b, 0, b.length);
        }

        @Override
        public int read(byte[] b, int off, int len) throws IOException {
            if (b == null) {
                throw new NullPointerException();
            }
            if (off < 0 || len < 0 || len > b.length - off) {
                throw new IndexOutOfBoundsException();
            }
            if (len == 0) {
                return 0;
            }
            long idx = opIndex.getAndIncrement();
            int capped = shortReadLength(len, seed, idx);
            return super.read(b, off, capped);
        }
    }

    public static List<String> resolveWithDnsChaos(
            String host,
            List<String> addresses,
            long seed,
            String mode) throws UnknownHostException {
        String normalized = mode == null ? "shuffle" : mode.trim().toLowerCase(Locale.ROOT);
        if ("nxdomain".equals(normalized)) {
            throw new UnknownHostException("rewind-dns-chaos: NXDOMAIN for " + host);
        }
        List<String> copy = addresses == null
                ? new ArrayList<String>()
                : new ArrayList<String>(addresses);
        if ("none".equals(normalized) || copy.size() <= 1) {
            return copy;
        }
        if ("reverse".equals(normalized)) {
            Collections.reverse(copy);
            return copy;
        }
        if (normalized.isEmpty() || "shuffle".equals(normalized)) {
            Collections.sort(copy, new Comparator<String>() {
                @Override
                public int compare(String a, String b) {
                    if (a == null && b == null) {
                        return 0;
                    }
                    if (a == null) {
                        return -1;
                    }
                    if (b == null) {
                        return 1;
                    }
                    return a.compareTo(b);
                }
            });
            long hostHash = host == null ? 0L : (long) host.hashCode();
            fisherYatesList(copy, new SplitMix64(seed ^ hostHash));
            return copy;
        }
        return copy;
    }

    public static void checkCertExpiryChaos(
            long notBeforeEpochMs,
            long notAfterEpochMs,
            long virtualNowEpochMs,
            long shiftDays) throws CertificateExpiredException, CertificateNotYetValidException {
        long effectiveNow = virtualNowEpochMs + shiftDays * MILLIS_PER_DAY;
        if (effectiveNow > notAfterEpochMs) {
            throw new CertificateExpiredException(
                    "rewind-cert-expiry-chaos: certificate expired at "
                            + notAfterEpochMs
                            + " (effectiveNow=" + effectiveNow + ")");
        }
        if (effectiveNow < notBeforeEpochMs) {
            throw new CertificateNotYetValidException(
                    "rewind-cert-expiry-chaos: certificate not valid until "
                            + notBeforeEpochMs
                            + " (effectiveNow=" + effectiveNow + ")");
        }
    }

    public static void recordNetFrame(
            long connId,
            RewindCapsuleV2Recorder.WireProtocol protocol,
            RewindCapsuleV2Recorder.WireDirection direction,
            byte[] payload) {
        RewindCapsuleV2Recorder.recordWireFrame(connId, protocol, direction, payload);
    }

    public static void loadNetReplayFrames(List<RewindCapsuleV2Recorder.WireFrame> frames) {
        synchronized (NET_REPLAY_LOCK) {
            NET_REPLAY_QUEUES.clear();
            if (frames == null) {
                return;
            }
            for (RewindCapsuleV2Recorder.WireFrame frame : frames) {
                if (frame == null
                        || frame.direction != RewindCapsuleV2Recorder.WireDirection.INBOUND) {
                    continue;
                }
                NetReplayKey key = new NetReplayKey(frame.connId, frame.protocol);
                ArrayDeque<byte[]> queue = NET_REPLAY_QUEUES.get(key);
                if (queue == null) {
                    queue = new ArrayDeque<byte[]>();
                    NET_REPLAY_QUEUES.put(key, queue);
                }
                byte[] bytes = frame.payloadBytes == null
                        ? new byte[0]
                        : Arrays.copyOf(frame.payloadBytes, frame.payloadBytes.length);
                queue.addLast(bytes);
            }
        }
    }

    public static void loadNetReplayFromRecorder() {
        loadNetReplayFrames(RewindCapsuleV2Recorder.snapshotWireFrames());
    }

    public static byte[] nextNetReplayInbound(
            long connId,
            RewindCapsuleV2Recorder.WireProtocol protocol) {
        if (protocol == null) {
            return null;
        }
        synchronized (NET_REPLAY_LOCK) {
            ArrayDeque<byte[]> queue = NET_REPLAY_QUEUES.get(new NetReplayKey(connId, protocol));
            if (queue == null || queue.isEmpty()) {
                return null;
            }
            byte[] next = queue.pollFirst();
            return next == null ? null : Arrays.copyOf(next, next.length);
        }
    }

    private static final class NetReplayKey {
        private final long connId;
        private final RewindCapsuleV2Recorder.WireProtocol protocol;

        NetReplayKey(long connId, RewindCapsuleV2Recorder.WireProtocol protocol) {
            this.connId = connId;
            this.protocol = protocol;
        }

        @Override
        public boolean equals(Object o) {
            if (this == o) {
                return true;
            }
            if (!(o instanceof NetReplayKey)) {
                return false;
            }
            NetReplayKey that = (NetReplayKey) o;
            return connId == that.connId && protocol == that.protocol;
        }

        @Override
        public int hashCode() {
            return Objects.hash(Long.valueOf(connId), protocol);
        }
    }
}
