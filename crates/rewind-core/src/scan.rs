//! Static flakiness & non-determinism smell scanner for Java, Kotlin, and Python.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use walkdir::{DirEntry, WalkDir};

/// Category of static flakiness smell detected by [`scan_directory`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SmellKind {
    Sleep,
    UnseededRandom,
    HardcodedPort,
    AbsolutePath,
    MutableStaticField,
    StaticMutableCollection,
    SharedDateFormat,
    WallClock,
    DefaultTimezone,
    DefaultLocale,
    ReflectionOrder,
    FixedTempFile,
}

impl SmellKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SmellKind::Sleep => "sleep",
            SmellKind::UnseededRandom => "unseeded_random",
            SmellKind::HardcodedPort => "hardcoded_port",
            SmellKind::AbsolutePath => "absolute_path",
            SmellKind::MutableStaticField => "mutable_static_field",
            SmellKind::StaticMutableCollection => "static_mutable_collection",
            SmellKind::SharedDateFormat => "shared_date_format",
            SmellKind::WallClock => "wall_clock",
            SmellKind::DefaultTimezone => "default_timezone",
            SmellKind::DefaultLocale => "default_locale",
            SmellKind::ReflectionOrder => "reflection_order",
            SmellKind::FixedTempFile => "fixed_temp_file",
        }
    }

    pub fn base_score(self) -> u32 {
        match self {
            SmellKind::Sleep => 90,
            SmellKind::StaticMutableCollection => 88,
            SmellKind::SharedDateFormat => 86,
            SmellKind::MutableStaticField => 85,
            SmellKind::UnseededRandom => 80,
            SmellKind::HardcodedPort => 75,
            SmellKind::FixedTempFile => 74,
            SmellKind::WallClock => 72,
            SmellKind::AbsolutePath => 70,
            SmellKind::DefaultTimezone => 70,
            SmellKind::ReflectionOrder => 68,
            SmellKind::DefaultLocale => 66,
        }
    }

    /// Kinds that are ubiquitous and usually harmless in production code: they only make a
    /// test flaky when a test executes them, so production hits are weighted down.
    pub fn is_scope_sensitive(self) -> bool {
        matches!(
            self,
            SmellKind::Sleep
                | SmellKind::UnseededRandom
                | SmellKind::WallClock
                | SmellKind::DefaultTimezone
                | SmellKind::DefaultLocale
                | SmellKind::ReflectionOrder
        )
    }

    pub fn severity(self) -> &'static str {
        severity_for_score(self.base_score())
    }
}

/// Severity band for a finding score: `high` (>= 85), `medium` (>= 60), `low` (< 60).
pub fn severity_for_score(score: u32) -> &'static str {
    if score >= 85 {
        "high"
    } else if score >= 60 {
        "medium"
    } else {
        "low"
    }
}

/// Score for shared state that is real but rarely pollutes tests (volatile singletons,
/// lazily initialised singletons, production port constants).
const LOW_SHARED_STATE_SCORE: u32 = 45;

impl fmt::Display for SmellKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A single static smell finding with file, line, severity, and suggested target.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanFinding {
    pub kind: SmellKind,
    pub severity: String,
    pub score: u32,
    pub file: String,
    pub line: u32,
    pub language: String,
    pub snippet: String,
    pub message: String,
    pub suggested_target: Option<String>,
    /// `"test"` when the file is test source, `"main"` for production source.
    #[serde(default)]
    pub scope: String,
}

impl ScanFinding {
    pub fn is_low(&self) -> bool {
        self.severity == "low"
    }
}

/// A test target worth running under Rewind, with the smell kinds (severity >= medium) that
/// lead to it, in ranked order.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanNextCheck {
    pub target: String,
    /// `"jvm"` or `"python"`.
    pub runtime: String,
    pub kinds: Vec<SmellKind>,
}

/// Ranked report returned by [`scan_directory`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanReport {
    pub root: String,
    pub files_scanned: usize,
    pub findings: Vec<ScanFinding>,
    pub counts_by_kind: BTreeMap<String, usize>,
    #[serde(default)]
    pub counts_by_severity: BTreeMap<String, usize>,
    pub next_targets: Vec<String>,
    #[serde(default)]
    pub next_checks: Vec<ScanNextCheck>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Lang {
    Java,
    Kotlin,
    Python,
}

impl Lang {
    fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "java" => Some(Lang::Java),
            "kt" | "kts" => Some(Lang::Kotlin),
            "py" => Some(Lang::Python),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Lang::Java => "java",
            Lang::Kotlin => "kotlin",
            Lang::Python => "python",
        }
    }
}

fn is_skipped_dir(entry: &DirEntry) -> bool {
    if !entry.file_type().is_dir() {
        return false;
    }
    let name = entry.file_name().to_string_lossy();
    matches!(
        name.as_ref(),
        ".git"
            | "build"
            | "target"
            | "node_modules"
            | ".venv"
            | ".gradle"
            | "__pycache__"
            | ".rewind"
            | ".rewind-rt"
    )
}

/// Strip `//` and `/* */` comments while preserving newlines, returning
/// `(without_comments, without_comments_or_strings)`.
fn strip_c_style_comments(src: &str, nested_block_comments: bool) -> (String, String) {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut no_comments = String::with_capacity(n);
    let mut no_strings = String::with_capacity(n);

    let mut i = 0usize;
    let mut block_depth = 0usize;
    let mut in_line_comment = false;
    let mut in_triple_quote = false;
    let mut in_double_quote = false;
    let mut in_char_quote = false;

    while i < n {
        let b = bytes[i];
        if b == b'\n' {
            no_comments.push('\n');
            no_strings.push('\n');
            in_line_comment = false;
            i += 1;
            continue;
        }

        if in_line_comment {
            no_comments.push(' ');
            no_strings.push(' ');
            i += 1;
            continue;
        }

        if block_depth > 0 {
            if nested_block_comments && i + 1 < n && b == b'/' && bytes[i + 1] == b'*' {
                block_depth += 1;
                no_comments.push_str("  ");
                no_strings.push_str("  ");
                i += 2;
                continue;
            }
            if i + 1 < n && b == b'*' && bytes[i + 1] == b'/' {
                block_depth -= 1;
                no_comments.push_str("  ");
                no_strings.push_str("  ");
                i += 2;
                continue;
            }
            no_comments.push(' ');
            no_strings.push(' ');
            i += 1;
            continue;
        }

        if in_triple_quote {
            if i + 2 < n && b == b'"' && bytes[i + 1] == b'"' && bytes[i + 2] == b'"' {
                in_triple_quote = false;
                no_comments.push_str("\"\"\"");
                no_strings.push_str("\"\"\"");
                i += 3;
                continue;
            }
            let ch = src[i..].chars().next().unwrap();
            no_comments.push(ch);
            no_strings.push(' ');
            i += ch.len_utf8();
            continue;
        }

        if in_double_quote {
            if b == b'\\' && i + 1 < n {
                let mut iter = src[i + 1..].chars();
                let next_ch = iter.next().unwrap();
                no_comments.push('\\');
                no_comments.push(next_ch);
                no_strings.push(' ');
                if next_ch != '\n' {
                    no_strings.push(' ');
                }
                i += 1 + next_ch.len_utf8();
                continue;
            }
            if b == b'"' {
                in_double_quote = false;
                no_comments.push('"');
                no_strings.push('"');
                i += 1;
                continue;
            }
            let ch = src[i..].chars().next().unwrap();
            no_comments.push(ch);
            no_strings.push(' ');
            i += ch.len_utf8();
            continue;
        }

        if in_char_quote {
            if b == b'\\' && i + 1 < n {
                let next_ch = src[i + 1..].chars().next().unwrap();
                no_comments.push('\\');
                no_comments.push(next_ch);
                no_strings.push(' ');
                if next_ch != '\n' {
                    no_strings.push(' ');
                }
                i += 1 + next_ch.len_utf8();
                continue;
            }
            if b == b'\'' {
                in_char_quote = false;
                no_comments.push('\'');
                no_strings.push('\'');
                i += 1;
                continue;
            }
            let ch = src[i..].chars().next().unwrap();
            no_comments.push(ch);
            no_strings.push(' ');
            i += ch.len_utf8();
            continue;
        }

        // Normal code state
        if i + 1 < n && b == b'/' && bytes[i + 1] == b'/' {
            in_line_comment = true;
            no_comments.push_str("  ");
            no_strings.push_str("  ");
            i += 2;
            continue;
        }
        if i + 1 < n && b == b'/' && bytes[i + 1] == b'*' {
            block_depth = 1;
            no_comments.push_str("  ");
            no_strings.push_str("  ");
            i += 2;
            continue;
        }
        if nested_block_comments
            && i + 2 < n
            && b == b'"'
            && bytes[i + 1] == b'"'
            && bytes[i + 2] == b'"'
        {
            in_triple_quote = true;
            no_comments.push_str("\"\"\"");
            no_strings.push_str("\"\"\"");
            i += 3;
            continue;
        }
        if b == b'"' {
            in_double_quote = true;
            no_comments.push('"');
            no_strings.push('"');
            i += 1;
            continue;
        }
        if b == b'\'' {
            in_char_quote = true;
            no_comments.push('\'');
            no_strings.push('\'');
            i += 1;
            continue;
        }

        let ch = src[i..].chars().next().unwrap();
        no_comments.push(ch);
        no_strings.push(ch);
        i += ch.len_utf8();
    }

    (no_comments, no_strings)
}

/// Strip `#` comments in Python while respecting `'...'`, `"..."`, `'''...'''`, and `"""..."""`.
fn strip_python_comments(src: &str) -> (String, String) {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut no_comments = String::with_capacity(n);
    let mut no_strings = String::with_capacity(n);

    let mut i = 0usize;
    let mut in_comment = false;
    let mut quote_char: Option<u8> = None;
    let mut triple = false;

    while i < n {
        let b = bytes[i];
        if b == b'\n' {
            no_comments.push('\n');
            no_strings.push('\n');
            in_comment = false;
            if !triple {
                quote_char = None;
            }
            i += 1;
            continue;
        }

        if in_comment {
            no_comments.push(' ');
            no_strings.push(' ');
            i += 1;
            continue;
        }

        if let Some(q) = quote_char {
            if b == b'\\' && i + 1 < n {
                let next_ch = src[i + 1..].chars().next().unwrap();
                no_comments.push('\\');
                no_comments.push(next_ch);
                no_strings.push(' ');
                if next_ch != '\n' {
                    no_strings.push(' ');
                }
                i += 1 + next_ch.len_utf8();
                continue;
            }
            if triple {
                if i + 2 < n && b == q && bytes[i + 1] == q && bytes[i + 2] == q {
                    quote_char = None;
                    triple = false;
                    for _ in 0..3 {
                        no_comments.push(q as char);
                        no_strings.push(q as char);
                    }
                    i += 3;
                    continue;
                }
            } else if b == q {
                quote_char = None;
                no_comments.push(q as char);
                no_strings.push(q as char);
                i += 1;
                continue;
            }

            let ch = src[i..].chars().next().unwrap();
            no_comments.push(ch);
            no_strings.push(' ');
            i += ch.len_utf8();
            continue;
        }

        if b == b'#' {
            in_comment = true;
            no_comments.push(' ');
            no_strings.push(' ');
            i += 1;
            continue;
        }

        if (b == b'"' || b == b'\'') && i + 2 < n && bytes[i + 1] == b && bytes[i + 2] == b {
            quote_char = Some(b);
            triple = true;
            for _ in 0..3 {
                no_comments.push(b as char);
                no_strings.push(b as char);
            }
            i += 3;
            continue;
        }
        if b == b'"' || b == b'\'' {
            quote_char = Some(b);
            triple = false;
            no_comments.push(b as char);
            no_strings.push(b as char);
            i += 1;
            continue;
        }

        let ch = src[i..].chars().next().unwrap();
        no_comments.push(ch);
        no_strings.push(ch);
        i += ch.len_utf8();
    }

    (no_comments, no_strings)
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn contains_word(haystack: &str, word: &str) -> bool {
    let bytes = haystack.as_bytes();
    let mut start = 0usize;
    while let Some(rel) = haystack[start..].find(word) {
        let idx = start + rel;
        let left_ok = idx == 0 || !is_ident_char(bytes[idx - 1]);
        let end = idx + word.len();
        let right_ok = end == bytes.len() || !is_ident_char(bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

fn has_empty_ctor_call(line: &str, prefix: &str) -> bool {
    let mut start = 0usize;
    while let Some(rel) = line[start..].find(prefix) {
        let idx = start + rel;
        let after = &line[idx + prefix.len()..];
        let trimmed = after.trim_start();
        if trimmed.starts_with(')') {
            return true;
        }
        start = idx + prefix.len();
    }
    false
}

fn detect_sleep(line: &str, lang: Lang) -> Option<&'static str> {
    match lang {
        Lang::Java | Lang::Kotlin => {
            if line.contains("Thread.sleep(") {
                return Some("Thread.sleep(...) introduces timing-dependent flakiness");
            }
            if line.contains("TimeUnit.") && line.contains(".sleep(") {
                return Some("TimeUnit.*.sleep(...) introduces timing-dependent flakiness");
            }
            if line.contains("LockSupport.parkNanos(") || line.contains("LockSupport.parkUntil(") {
                return Some("LockSupport timed park introduces timing-dependent flakiness");
            }
        }
        Lang::Python => {
            if line.contains("time.sleep(") || line.contains("asyncio.sleep(") {
                return Some("sleep(...) call introduces timing-dependent flakiness");
            }
        }
    }
    None
}

fn detect_unseeded_random(line: &str, lang: Lang) -> Option<&'static str> {
    match lang {
        Lang::Java | Lang::Kotlin => {
            if has_empty_ctor_call(line, "new Random(")
                || has_empty_ctor_call(line, "new java.util.Random(")
                || has_empty_ctor_call(line, "new SecureRandom(")
                || has_empty_ctor_call(line, "new java.security.SecureRandom(")
            {
                return Some("Unseeded Random() constructor produces non-deterministic values");
            }
            if line.contains("Math.random(") {
                return Some("Math.random() uses global unseeded RNG");
            }
            if line.contains("ThreadLocalRandom.current(") {
                return Some("ThreadLocalRandom.current() is unseeded");
            }
            if lang == Lang::Kotlin
                && (line.contains("Random.Default")
                    || line.contains("Random.nextInt(")
                    || line.contains("Random.nextLong(")
                    || line.contains("Random.nextDouble(")
                    || line.contains("Random.nextBoolean("))
            {
                return Some("Kotlin Random.Default is unseeded");
            }
        }
        Lang::Python => {
            for pat in [
                "random.random(",
                "random.randint(",
                "random.choice(",
                "random.shuffle(",
                "random.uniform(",
                "random.randrange(",
                "random.sample(",
            ] {
                if line.contains(pat) {
                    return Some("Python module-level random call uses unseeded global RNG");
                }
            }
            if has_empty_ctor_call(line, "random.Random(") {
                return Some("Unseeded random.Random() produces non-deterministic values");
            }
        }
    }
    None
}

fn parse_leading_port(s: &str) -> Option<u16> {
    let digits: String = s.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    let val = digits.parse::<u32>().ok()?;
    if val == 0 || val > 65535 {
        return None;
    }
    Some(val as u16)
}

/// Port literal at a bind/connect site (`new ServerSocket(8080)`, `.bind(8080)`,
/// `.port(8080)`, `localhost:8080`, ...) or in a `port = 8080` assignment. Returns the
/// port and whether it came from a bare `port = N` assignment (as opposed to a bind site).
fn detect_hardcoded_port(line: &str) -> Option<(u16, bool)> {
    detect_port_bind_site(line)
        .map(|p| (p, false))
        .or_else(|| detect_port_assignment(line).map(|p| (p, true)))
}

fn detect_port_bind_site(line: &str) -> Option<u16> {
    for pat in [".port(", "bind("] {
        let mut pos = 0usize;
        while let Some(rel) = line[pos..].find(pat) {
            let idx = pos + rel;
            let after = &line[idx + pat.len()..];
            if let Some(port) = parse_leading_port(after.trim_start()) {
                let rest = after.trim_start().trim_start_matches(|c: char| c.is_ascii_digit());
                if rest.trim_start().starts_with(')') {
                    return Some(port);
                }
            }
            pos = idx + pat.len();
        }
    }
    for pat in ["ServerSocket(", "InetSocketAddress(", "new Socket(", ".bind("] {
        if let Some(idx) = line.find(pat) {
            let after = line[idx + pat.len()..].trim_start();
            // Handle either `new ServerSocket(8080)` or `new InetSocketAddress("127.0.0.1", 8080)`
            if let Some(port) = parse_leading_port(after) {
                return Some(port);
            }
            // `new ServerSocket(0, 50)`: the second argument is a backlog, not a port.
            if pat == "ServerSocket(" || after.starts_with(|c: char| c.is_ascii_digit()) {
                continue;
            }
            if let Some(comma) = after.find(',') {
                if let Some(port) = parse_leading_port(after[comma + 1..].trim_start()) {
                    return Some(port);
                }
            }
        }
    }

    // Host/URL `:port` patterns such as `localhost:8080`, `127.0.0.1:9000`, `0.0.0.0:5000`
    let lower = line.to_ascii_lowercase();
    for prefix in ["localhost:", "127.0.0.1:", "0.0.0.0:", "[::1]:"] {
        if let Some(idx) = lower.find(prefix) {
            if let Some(port) = parse_leading_port(&lower[idx + prefix.len()..]) {
                return Some(port);
            }
        }
    }

    if let Some(scheme_idx) = lower.find("http://").or_else(|| lower.find("https://")) {
        if let Some((_, rest)) = lower[scheme_idx..].split_once("://") {
            if let Some((_, after_colon)) = rest.split_once(':') {
                if let Some(port) = parse_leading_port(after_colon) {
                    return Some(port);
                }
            }
        }
    }

    None
}

/// `port = 8080`, `port: 8080`, `SERVER_PORT = 9090`, `server.port=8080`.
fn detect_port_assignment(line: &str) -> Option<u16> {
    let lower = line.to_ascii_lowercase();
    let mut pos = 0usize;
    while let Some(rel) = lower[pos..].find("port") {
        let idx = pos + rel;
        let left_ok = idx == 0 || !lower.as_bytes()[idx - 1].is_ascii_alphanumeric();
        let after = &lower[idx + 4..];
        let right_ok = after.starts_with(|c: char| c.is_whitespace() || c == '=' || c == ':');
        if left_ok && right_ok {
            let trimmed = after.trim_start();
            if let Some(rest) = trimmed.strip_prefix('=').or_else(|| trimmed.strip_prefix(':')) {
                // Avoid `==`
                if !rest.starts_with('=') {
                    if let Some(port) = parse_leading_port(rest.trim_start()) {
                        return Some(port);
                    }
                }
            }
        }
        pos = idx + 4;
    }
    None
}

/// Whether `line` declares a constant (`static final`, `const val`, or a Python module-level
/// `UPPER_CASE = ...`), i.e. a value that is not by itself a bind site.
fn is_constant_declaration(line: &str, lang: Lang) -> bool {
    match lang {
        Lang::Java | Lang::Kotlin => {
            (contains_word(line, "static") && contains_word(line, "final"))
                || (contains_word(line, "const") && contains_word(line, "val"))
        }
        Lang::Python => {
            let trimmed = line.trim_start();
            line.len() == trimmed.len()
                && trimmed.split_once('=').is_some_and(|(lhs, _)| {
                    let lhs = lhs.trim();
                    !lhs.is_empty()
                        && lhs
                            .bytes()
                            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                })
        }
    }
}

/// `prefix` occurs with a non-identifier character (or line start) on its left.
fn find_bounded(line: &str, prefix: &str) -> Vec<usize> {
    let bytes = line.as_bytes();
    let mut out = Vec::new();
    let mut pos = 0usize;
    while let Some(rel) = line[pos..].find(prefix) {
        let idx = pos + rel;
        if idx == 0 || !is_ident_char(bytes[idx - 1]) {
            out.push(idx);
        }
        pos = idx + prefix.len();
    }
    out
}

/// `name(` called with an empty argument list, with an identifier boundary on the left.
fn has_bounded_empty_call(line: &str, prefix: &str) -> bool {
    find_bounded(line, prefix)
        .into_iter()
        .any(|idx| line[idx + prefix.len()..].trim_start().starts_with(')'))
}

/// Argument text of the first bounded `prefix(` call (prefix includes the `(`), up to the
/// matching `)` on the same line.
fn bounded_call_args<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    let idx = *find_bounded(line, prefix).first()?;
    let start = idx + prefix.len();
    let mut depth = 0i32;
    for (off, ch) in line[start..].char_indices() {
        match ch {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' if depth == 0 => return Some(&line[start..start + off]),
            ')' | ']' | '}' => depth -= 1,
            _ => {}
        }
    }
    Some(&line[start..])
}

fn has_top_level_comma(args: &str) -> bool {
    let mut depth = 0i32;
    for ch in args.chars() {
        match ch {
            '(' | '[' | '{' | '<' => depth += 1,
            ')' | ']' | '}' | '>' => depth -= 1,
            ',' if depth == 0 => return true,
            _ => {}
        }
    }
    false
}

/// A detector hit: message and whether it is a global mutation (`TimeZone.setDefault`).
struct Hit {
    message: String,
    global: bool,
}

/// Score of a global-state mutation (`TimeZone.setDefault`, `Locale.setDefault`): high in
/// both test and production code.
const GLOBAL_MUTATION_SCORE: u32 = 92;

#[allow(clippy::too_many_arguments)]
fn push_hit(
    findings: &mut Vec<ScanFinding>,
    kind: SmellKind,
    hit: Hit,
    rel_file: &str,
    line: u32,
    lang: Lang,
    snippet: &str,
    suggested_target: &Option<String>,
) {
    let score = if hit.global {
        GLOBAL_MUTATION_SCORE
    } else {
        kind.base_score()
    };
    push_finding_scored(
        findings,
        kind,
        score,
        rel_file,
        line,
        lang,
        snippet,
        hit.message,
        suggested_target,
    );
}

impl Hit {
    fn new(message: impl Into<String>) -> Self {
        Hit { message: message.into(), global: false }
    }
    fn global(message: impl Into<String>) -> Self {
        Hit { message: message.into(), global: true }
    }
}

fn detect_wall_clock(line: &str, lang: Lang) -> Option<Hit> {
    match lang {
        Lang::Java | Lang::Kotlin => {
            if line.contains("System.currentTimeMillis(") {
                return Some(Hit::new(
                    "System.currentTimeMillis() reads the wall clock; results change with time of day (inject a Clock)",
                ));
            }
            for call in [
                "Instant.now(",
                "LocalDate.now(",
                "LocalDateTime.now(",
                "LocalTime.now(",
                "ZonedDateTime.now(",
                "OffsetDateTime.now(",
                "OffsetTime.now(",
                "Year.now(",
                "YearMonth.now(",
                "MonthDay.now(",
                "Calendar.getInstance(",
                "Date(",
            ] {
                if has_bounded_empty_call(line, call) {
                    let shown = if call == "Date(" { "new Date(" } else { call };
                    return Some(Hit::new(format!(
                        "{shown}) reads the wall clock; results change with date/time of day (pass a Clock)"
                    )));
                }
            }
        }
        Lang::Python => {
            for call in ["datetime.now(", "datetime.today(", "datetime.utcnow(", "date.today(", "time.time("] {
                if has_bounded_empty_call(line, call) {
                    return Some(Hit::new(format!(
                        "{call}) reads the wall clock; results change with date/time of day (inject or freeze time)"
                    )));
                }
            }
        }
    }
    None
}

fn detect_default_timezone(line: &str, lang: Lang) -> Option<Hit> {
    match lang {
        Lang::Java | Lang::Kotlin => {
            if !find_bounded(line, "TimeZone.setDefault(").is_empty() {
                return Some(Hit::global(
                    "TimeZone.setDefault(...) mutates JVM-global state observed by every later test",
                ));
            }
            for call in ["TimeZone.getDefault(", "ZoneId.systemDefault(", "ZoneOffset.systemDefault("] {
                if has_bounded_empty_call(line, call) {
                    return Some(Hit::new(format!(
                        "{call}) depends on the machine time zone (use an explicit ZoneId)"
                    )));
                }
            }
            if let Some(args) = bounded_call_args(line, "SimpleDateFormat(") {
                if !args.trim().is_empty() && !has_top_level_comma(args) && !line.contains("setTimeZone") {
                    return Some(Hit::new(
                        "SimpleDateFormat without an explicit TimeZone/Locale formats in the machine default zone",
                    ));
                }
            }
        }
        Lang::Python => {
            if let Some(args) = bounded_call_args(line, "fromtimestamp(") {
                if !args.trim().is_empty() && !has_top_level_comma(args) {
                    return Some(Hit::new(
                        "fromtimestamp(...) without tz= converts in the machine default time zone",
                    ));
                }
            }
        }
    }
    None
}

/// `String.format("...")` literal containing a locale-sensitive conversion (`%f`, `%e`,
/// `%g`, `%a`, or the `,` grouping flag).
fn has_locale_sensitive_format_literal(literal_line: &str) -> bool {
    for idx in find_bounded(literal_line, "String.format(") {
        let rest = literal_line[idx + "String.format(".len()..].trim_start();
        let Some(body) = rest.strip_prefix('"') else {
            continue;
        };
        let body = body.split('"').next().unwrap_or("");
        let bytes = body.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'%' {
                let mut j = i + 1;
                let mut grouping = false;
                while j < bytes.len() && b"-#+ 0,(".contains(&bytes[j]) {
                    grouping |= bytes[j] == b',';
                    j += 1;
                }
                while j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b'.') {
                    j += 1;
                }
                if grouping || (j < bytes.len() && b"fFeEgGaA".contains(&bytes[j])) {
                    return true;
                }
                i = j.max(i + 1);
                continue;
            }
            i += 1;
        }
    }
    false
}

fn detect_default_locale(code_line: &str, literal_line: &str, lang: Lang) -> Option<Hit> {
    match lang {
        Lang::Java | Lang::Kotlin => {
            if !find_bounded(code_line, "Locale.setDefault(").is_empty() {
                return Some(Hit::global(
                    "Locale.setDefault(...) mutates JVM-global state observed by every later test",
                ));
            }
            for call in [".toUpperCase(", ".toLowerCase("] {
                if code_line
                    .match_indices(call)
                    .any(|(i, _)| code_line[i + call.len()..].trim_start().starts_with(')'))
                {
                    return Some(Hit::new(format!(
                        "{call}) uses the default locale (Turkish dotless i); pass Locale.ROOT"
                    )));
                }
            }
            if lang == Lang::Java && has_locale_sensitive_format_literal(literal_line) {
                return Some(Hit::new(
                    "String.format without a Locale renders decimals/grouping in the default locale",
                ));
            }
            for call in [
                "NumberFormat.getInstance(",
                "NumberFormat.getNumberInstance(",
                "NumberFormat.getCurrencyInstance(",
                "NumberFormat.getPercentInstance(",
                "NumberFormat.getIntegerInstance(",
            ] {
                if has_bounded_empty_call(code_line, call) {
                    return Some(Hit::new(format!(
                        "{call}) formats with the default locale; pass an explicit Locale"
                    )));
                }
            }
            if let Some(args) = bounded_call_args(code_line, "DecimalFormat(") {
                if !args.trim().is_empty() && !has_top_level_comma(args) {
                    return Some(Hit::new(
                        "DecimalFormat without DecimalFormatSymbols uses the default locale's separators",
                    ));
                }
            }
        }
        Lang::Python => {
            if !find_bounded(code_line, "locale.setlocale(").is_empty() {
                return Some(Hit::global(
                    "locale.setlocale(...) mutates process-global state observed by every later test",
                ));
            }
        }
    }
    None
}

fn detect_reflection_order(line: &str, lang: Lang) -> Option<Hit> {
    if lang == Lang::Python || line.contains("sort") || line.contains("Comparator") {
        return None;
    }
    for call in [
        ".getDeclaredFields(",
        ".getDeclaredMethods(",
        ".getDeclaredConstructors(",
        ".getMethods(",
        ".getFields(",
        ".getConstructors(",
    ] {
        if line
            .match_indices(call)
            .any(|(i, _)| line[i + call.len()..].trim_start().starts_with(')'))
        {
            return Some(Hit::new(format!(
                "{call}) order is unspecified by the JVM; sort before relying on it"
            )));
        }
    }
    if lang == Lang::Kotlin {
        for prop in [".declaredFields", ".declaredMethods", ".declaredConstructors"] {
            if line.match_indices(prop).any(|(i, _)| {
                line.as_bytes()
                    .get(i + prop.len())
                    .map_or(true, |b| !is_ident_char(*b))
            }) {
                return Some(Hit::new(format!(
                    "{prop} order is unspecified by the JVM; sort before relying on it"
                )));
            }
        }
    }
    None
}

/// A fixed-name file under the shared temp directory (`java.io.tmpdir` + constant name,
/// `tempfile.gettempdir()` + constant name). `/tmp/...` literals are handled by the caller.
fn detect_fixed_temp_file(literal_line: &str, lang: Lang) -> Option<Hit> {
    let builds_path = |l: &str| {
        ["File(", "Paths.get(", "Path.of(", "resolve(", "+", "path.join(", "Path("]
            .iter()
            .any(|p| l.contains(p))
    };
    let unique = ["createTemp", "mkstemp", "mkdtemp", "TemporaryFile", "TemporaryDirectory", "@TempDir", "TemporaryFolder"];
    if unique.iter().any(|u| literal_line.contains(u)) {
        return None;
    }
    let hit = match lang {
        Lang::Java | Lang::Kotlin => literal_line.contains("\"java.io.tmpdir\""),
        Lang::Python => literal_line.contains("gettempdir("),
    };
    if hit && builds_path(literal_line) {
        return Some(Hit::new(
            "Fixed file name under the shared temp dir collides across parallel/repeated runs (use createTempFile / @TempDir)",
        ));
    }
    None
}

/// Mutable collection classes whose constructor creates shared mutable state.
const MUTABLE_COLLECTION_TYPES: [&str; 29] = [
    "ArrayList",
    "LinkedList",
    "HashMap",
    "HashSet",
    "LinkedHashMap",
    "LinkedHashSet",
    "TreeMap",
    "TreeSet",
    "ConcurrentHashMap",
    "ConcurrentSkipListMap",
    "ConcurrentSkipListSet",
    "CopyOnWriteArrayList",
    "CopyOnWriteArraySet",
    "ConcurrentLinkedQueue",
    "ConcurrentLinkedDeque",
    "ArrayDeque",
    "Vector",
    "Stack",
    "Hashtable",
    "Properties",
    "IdentityHashMap",
    "WeakHashMap",
    "EnumMap",
    "PriorityQueue",
    "LinkedBlockingQueue",
    "LinkedBlockingDeque",
    "ArrayBlockingQueue",
    "PriorityBlockingQueue",
    "BitSet",
];

/// Factory calls that return a fresh mutable collection.
const MUTABLE_COLLECTION_FACTORIES: [&str; 26] = [
    "Lists.newArrayList(",
    "Lists.newLinkedList(",
    "Lists.newCopyOnWriteArrayList(",
    "Maps.newHashMap(",
    "Maps.newLinkedHashMap(",
    "Maps.newTreeMap(",
    "Maps.newConcurrentMap(",
    "Maps.newIdentityHashMap(",
    "Sets.newHashSet(",
    "Sets.newLinkedHashSet(",
    "Sets.newTreeSet(",
    "Sets.newConcurrentHashSet(",
    "HashMultimap.create(",
    "ArrayListMultimap.create(",
    "Collections.synchronizedList(",
    "Collections.synchronizedMap(",
    "Collections.synchronizedSet(",
    "ConcurrentHashMap.newKeySet(",
    "mutableListOf(",
    "mutableMapOf(",
    "mutableSetOf(",
    "arrayListOf(",
    "hashMapOf(",
    "hashSetOf(",
    "linkedMapOf(",
    "linkedSetOf(",
];

/// Markers of an unmodifiable/immutable collection: such a static is not shared mutable state.
const IMMUTABLE_COLLECTION_MARKERS: [&str; 10] = [
    "unmodifiable",
    "Immutable",
    "List.of(",
    "Set.of(",
    "Map.of(",
    "Map.ofEntries(",
    "Collections.empty",
    "Collections.singleton",
    ".copyOf(",
    "emptyList(",
];

/// Whether an initializer expression creates a mutable collection that stays mutable.
fn creates_mutable_collection(init: &str, lang: Lang) -> bool {
    if IMMUTABLE_COLLECTION_MARKERS.iter().any(|m| init.contains(m)) || init.contains("ThreadLocal") {
        return false;
    }
    // Factories match with or without explicit type arguments: `mutableListOf<String>()`.
    if MUTABLE_COLLECTION_FACTORIES.iter().any(|f| {
        let name = f.trim_end_matches('(');
        find_bounded(init, name).into_iter().any(|idx| {
            let after = init[idx + name.len()..].trim_start();
            after.starts_with('(') || after.starts_with('<')
        })
    }) {
        return true;
    }
    MUTABLE_COLLECTION_TYPES.iter().any(|ty| {
        find_bounded(init, ty).into_iter().any(|idx| {
            let after = init[idx + ty.len()..].trim_start();
            if !(after.starts_with('(') || after.starts_with('<')) {
                return false;
            }
            let before = init[..idx].trim_end();
            lang == Lang::Kotlin
                || before.ends_with("new")
                || (before.ends_with('.') && contains_word(before, "new"))
        })
    })
}

/// `static final List<String> ITEMS = new ArrayList<>();` (the canonical order-dependent-test
/// polluter). `next_line` covers initializers wrapped onto the following line.
fn detect_java_static_mutable_collection(
    code_line: &str,
    next_line: Option<&str>,
) -> Option<(String, String)> {
    if !contains_word(code_line, "final") || !is_java_static_field_line(code_line) {
        return None;
    }
    let (_ty, name, init) = parse_java_field_decl(code_line.trim())?;
    let mut init = init?;
    if init.trim().is_empty() {
        init = next_line.unwrap_or("").trim().to_string();
    }
    creates_mutable_collection(&init, Lang::Java).then(|| {
        let msg = format!("Static mutable collection `{name}` keeps entries across tests (order-dependent test polluter)");
        (name, msg)
    })
}

/// Types whose instances are not thread-safe and keep mutable parse/format state.
const SHARED_FORMAT_TYPES: [&str; 8] = [
    "SimpleDateFormat",
    "DateFormat",
    "Calendar",
    "GregorianCalendar",
    "NumberFormat",
    "DecimalFormat",
    "MessageFormat",
    "ChoiceFormat",
];

/// A `static` field holding a `SimpleDateFormat`/`Calendar`/`NumberFormat`/... (not wrapped in
/// a `ThreadLocal`). Java: declared type; Kotlin: declared type or constructor call.
fn detect_shared_date_format(decl_line: &str, lang: Lang) -> Option<String> {
    if decl_line.contains("ThreadLocal") {
        return None;
    }
    let (ty, name) = match lang {
        Lang::Java => {
            if !is_java_static_field_line(decl_line) {
                return None;
            }
            let (ty, name, _) = parse_java_field_decl(decl_line.trim())?;
            (ty, name)
        }
        Lang::Kotlin => {
            let lhs = decl_line.split('=').next().unwrap_or("");
            let name = lhs
                .split(|c: char| c.is_whitespace() || c == ':')
                .filter(|w| !w.is_empty())
                .skip_while(|w| *w != "val" && *w != "var")
                .nth(1)
                .unwrap_or("")
                .to_string();
            (decl_line.to_string(), name)
        }
        Lang::Python => return None,
    };
    let base = ty
        .split(|c| c == '<' || c == '[')
        .next()
        .unwrap_or("")
        .rsplit('.')
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    let matched = match lang {
        Lang::Java => SHARED_FORMAT_TYPES.contains(&base.as_str()),
        _ => SHARED_FORMAT_TYPES.iter().any(|t| contains_word(&ty, t)),
    };
    matched.then(|| {
        format!("Static `{name}` shares a non-thread-safe formatter/calendar across threads and tests (use DateTimeFormatter or a ThreadLocal)")
    })
}

fn detect_absolute_path(line: &str) -> Option<&'static str> {
    let bytes = line.as_bytes();
    for prefix in ["/var/tmp/", "/tmp/", "/Users/", "/home/"] {
        let mut pos = 0usize;
        while let Some(rel) = line[pos..].find(prefix) {
            let idx = pos + rel;
            let prev_ok = idx == 0
                || matches!(
                    bytes[idx - 1],
                    b'"' | b'\'' | b'(' | b'=' | b',' | b' ' | b'\t' | b'['
                );
            if prev_ok {
                return Some(prefix);
            }
            pos = idx + prefix.len();
        }
    }
    for exact in ["\"/tmp\"", "'/tmp'"] {
        if line.contains(exact) {
            return Some("/tmp");
        }
    }
    None
}

/// File-level facts used to grade Java static fields.
struct JavaFileCtx {
    /// Simple names of classes/interfaces/enums/records declared in the file.
    declared_types: BTreeSet<String>,
    /// Comment- and string-free source with all whitespace removed (for `if(x==null)` counts).
    compact: String,
    /// Comment- and string-free source.
    code: String,
    /// Byte ranges of `static { ... }` initializer blocks within `code`.
    static_blocks: Vec<(usize, usize)>,
}

/// Collection mutators: a call `NAME.<mutator>(` outside class init means shared mutable state.
const COLLECTION_MUTATORS: [&str; 20] = [
    "add", "addAll", "put", "putAll", "putIfAbsent", "remove", "removeIf", "removeAll",
    "retainAll", "clear", "set", "compute", "computeIfAbsent", "computeIfPresent", "merge",
    "offer", "push", "poll", "addFirst", "addLast",
];

impl JavaFileCtx {
    fn new(no_strings: &str) -> Self {
        let mut declared_types = BTreeSet::new();
        for kw in ["class", "interface", "enum", "record"] {
            let mut pos = 0usize;
            while let Some(rel) = no_strings[pos..].find(kw) {
                let idx = pos + rel;
                pos = idx + kw.len();
                let left_ok = idx == 0 || !is_ident_char(no_strings.as_bytes()[idx - 1]);
                let rest = &no_strings[pos..];
                if !left_ok || !rest.starts_with(|c: char| c.is_whitespace()) {
                    continue;
                }
                let name: String = rest
                    .trim_start()
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_')
                    .collect();
                if !name.is_empty() {
                    declared_types.insert(name);
                }
            }
        }
        let compact: String = no_strings.chars().filter(|c| !c.is_whitespace()).collect();
        let mut static_blocks = Vec::new();
        for kw in find_bounded(no_strings, "static") {
            let after = &no_strings[kw + "static".len()..];
            if !after.trim_start().starts_with('{') {
                continue;
            }
            let start = kw + "static".len() + (after.len() - after.trim_start().len());
            let mut depth = 0i32;
            for (off, b) in no_strings.as_bytes()[start..].iter().enumerate() {
                match b {
                    b'{' => depth += 1,
                    b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            static_blocks.push((start, start + off));
                            break;
                        }
                    }
                    _ => {}
                }
            }
        }
        JavaFileCtx {
            declared_types,
            compact,
            code: no_strings.to_string(),
            static_blocks,
        }
    }

    fn in_static_init(&self, pos: usize) -> bool {
        self.static_blocks.iter().any(|&(a, b)| pos >= a && pos <= b)
    }

    /// Occurrences of `name` (identifier-bounded) outside `static {}` blocks for which
    /// `is_write(text before, text after)` (both whitespace-trimmed) holds.
    fn uses_outside_init(&self, name: &str, is_write: impl Fn(&str, &str) -> bool) -> usize {
        let bytes = self.code.as_bytes();
        find_bounded(&self.code, name)
            .into_iter()
            .filter(|&idx| {
                let end = idx + name.len();
                end == bytes.len() || !is_ident_char(bytes[end])
            })
            .filter(|&idx| !self.in_static_init(idx))
            .filter(|&idx| {
                is_write(
                    self.code[..idx].trim_end(),
                    self.code[idx + name.len()..].trim_start(),
                )
            })
            .count()
    }

    /// Assignments (`=`, compound, `++`/`--`) to `name` outside class init, minus the
    /// declaration's own initializer.
    fn writes_after_init(&self, name: &str, has_initializer: bool) -> usize {
        let writes = self.uses_outside_init(name, |before, after| {
            let assign = (after.starts_with('=') && !after.starts_with("=="))
                || ["+=", "-=", "*=", "/=", "%=", "|=", "&=", "^=", "<<=", ">>=", "++", "--"]
                    .iter()
                    .any(|op| after.starts_with(op));
            assign || before.ends_with("++") || before.ends_with("--")
        });
        writes.saturating_sub(usize::from(has_initializer))
    }

    /// Mutator calls (`NAME.add(`, `NAME.put(`, ...) outside class init.
    fn mutations_after_init(&self, name: &str) -> usize {
        self.uses_outside_init(name, |_, after| {
            after.strip_prefix('.').is_some_and(|rest| {
                let rest = rest.trim_start();
                COLLECTION_MUTATORS.iter().any(|m| {
                    rest.strip_prefix(m)
                        .is_some_and(|r| r.trim_start().starts_with('('))
                })
            })
        })
    }

    fn null_checks(&self, name: &str) -> usize {
        self.compact.matches(&format!("if({name}==null)")).count()
            + self.compact.matches(&format!("if(null=={name})")).count()
    }
}

const JAVA_MODIFIERS: [&str; 9] = [
    "public",
    "private",
    "protected",
    "static",
    "volatile",
    "transient",
    "final",
    "synchronized",
    "native",
];

/// Split a Java field declaration into `(declared type, field name, initializer text)`.
fn parse_java_field_decl(trimmed: &str) -> Option<(String, String, Option<String>)> {
    let (lhs, init) = match trimmed.find('=') {
        Some(eq) => (&trimmed[..eq], Some(trimmed[eq + 1..].trim().to_string())),
        None => (trimmed.trim_end_matches(';'), None),
    };
    let lhs = lhs.trim();
    let name_start = lhs
        .rfind(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
        .map(|i| i + 1)
        .unwrap_or(0);
    let name = lhs[name_start..].to_string();
    if name.is_empty() {
        return None;
    }
    let mut ty = lhs[..name_start].trim().to_string();
    loop {
        let t = ty.trim_start();
        if let Some(rest) = t.strip_prefix('@') {
            let end = rest
                .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.'))
                .unwrap_or(rest.len());
            ty = rest[end..].to_string();
            continue;
        }
        let word: String = t.chars().take_while(|c| c.is_alphanumeric()).collect();
        if !word.is_empty() && JAVA_MODIFIERS.contains(&word.as_str()) {
            ty = t[word.len()..].to_string();
            continue;
        }
        break;
    }
    Some((ty.trim().to_string(), name, init))
}

/// Grade a Java line that may declare a non-final static field. Returns `(score, message)`.
fn grade_java_mutable_static(
    line: &str,
    ctx: &JavaFileCtx,
    test_source: bool,
) -> Option<(u32, String)> {
    if !detect_java_mutable_static(line) {
        return None;
    }
    let trimmed = line.trim();
    let (ty, name, init) = parse_java_field_decl(trimmed)?;
    let base_ty = ty
        .split(|c| c == '<' || c == '[')
        .next()
        .unwrap_or("")
        .rsplit('.')
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    let uninitialized = init.as_deref().map_or(true, |i| i.trim_end_matches(';').trim() == "null");
    if ctx.declared_types.contains(&base_ty) && uninitialized && !ty.contains('[') {
        if !contains_word(line, "volatile") && ctx.null_checks(&name) >= 2 {
            return Some((
                90,
                format!("Double-checked locking on non-volatile static `{name}` publishes a partially constructed object"),
            ));
        }
        if contains_word(line, "volatile") {
            return Some((
                LOW_SHARED_STATE_SCORE,
                format!("Static volatile singleton `{name}`: shared state, rarely test pollution"),
            ));
        }
        return Some((
            LOW_SHARED_STATE_SCORE,
            format!("Lazily initialised static singleton `{name}`: shared state, rarely test pollution"),
        ));
    }
    if contains_word(line, "volatile") {
        return Some((
            LOW_SHARED_STATE_SCORE,
            format!("Static volatile field `{name}` (handler/flag): shared state, rarely test pollution"),
        ));
    }
    // Production statics that are never written outside class init and are private (no other
    // class can write them) or named like constants are effectively final: missing `final`,
    // not shared mutable state. Test code keeps them (cheap to fix, often written reflectively).
    let constant_name = name.bytes().any(|b| b.is_ascii_uppercase())
        && name.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
    if !test_source
        && (contains_word(line, "private") || constant_name)
        && ctx.writes_after_init(&name, init.is_some()) == 0
    {
        return Some((
            LOW_SHARED_STATE_SCORE,
            format!("Static `{name}` is never reassigned after class init: effectively final (add `final`)"),
        ));
    }
    if base_ty == "String" {
        return Some((
            70,
            format!("Non-final static String `{name}` can be reassigned by one test and observed by another"),
        ));
    }
    Some((85, format!("Mutable static field `{name}` leaks state between tests")))
}

fn detect_java_mutable_static(line: &str) -> bool {
    !contains_word(line, "final") && is_java_static_field_line(line)
}

/// Whether a comment/string-free Java line declares a `static` field (not a static block,
/// import, nested type, or method signature).
fn is_java_static_field_line(line: &str) -> bool {
    if !contains_word(line, "static") {
        return false;
    }
    let trimmed = line.trim();
    if trimmed.starts_with("static {")
        || trimmed.starts_with("static{")
        || matches!(
            trimmed.split_whitespace().next(),
            Some("import" | "package" | "requires" | "exports" | "opens" | "uses" | "provides" | "module")
        )
        || contains_word(trimmed, "class")
        || contains_word(trimmed, "interface")
        || contains_word(trimmed, "enum")
        || contains_word(trimmed, "record")
    {
        return false;
    }
    // Exclude method signatures: `(` appearing before `=` (or no `=` and has `(`).
    let eq_idx = trimmed.find('=');
    let paren_idx = trimmed.find('(');
    match (eq_idx, paren_idx) {
        (Some(eq), Some(paren)) if paren < eq => return false,
        (None, Some(_)) => return false,
        _ => {}
    }
    eq_idx.is_some() || trimmed.ends_with(';')
}

fn is_python_dunder_metadata_name(ident: &str) -> bool {
    matches!(
        ident,
        "__all__"
            | "__lazy_modules__"
            | "__version__"
            | "__version_info__"
            | "__author__"
            | "__authors__"
            | "__email__"
            | "__license__"
            | "__copyright__"
            | "__credits__"
            | "__maintainer__"
            | "__status__"
            | "__title__"
            | "__description__"
            | "__url__"
            | "__docformat__"
    )
}

fn is_python_docs_conf_path(rel_file: &str) -> bool {
    rel_file == "docs/conf.py"
        || rel_file.ends_with("/docs/conf.py")
        || rel_file == "doc/conf.py"
        || rel_file.ends_with("/doc/conf.py")
}

fn detect_python_mutable_global(line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.starts_with("global ") {
        return true;
    }
    // Module-level (column 0) mutable collection initialization.
    if line.len() == trimmed.len() && !trimmed.is_empty() {
        if let Some(eq_idx) = trimmed.find('=') {
            let lhs = trimmed[..eq_idx].trim();
            let rhs = trimmed[eq_idx + 1..].trim_start();
            let ident = lhs
                .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .find(|s| !s.is_empty())
                .unwrap_or("");
            if is_python_dunder_metadata_name(ident) {
                return false;
            }
            if !lhs.is_empty()
                && !lhs.contains('(')
                && !lhs.starts_with("if ")
                && !rhs.starts_with('=')
                && (rhs.starts_with('[')
                    || rhs.starts_with('{')
                    || rhs.starts_with("set(")
                    || rhs.starts_with("defaultdict(")
                    || rhs.starts_with("deque("))
            {
                return true;
            }
        }
    }
    false
}

fn extract_java_kotlin_package(src: &str) -> Option<String> {
    for line in src.lines().take(30) {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("package ") {
            let pkg = rest.trim_end_matches(';').trim();
            if !pkg.is_empty() {
                return Some(pkg.to_string());
            }
        }
    }
    None
}

fn jvm_target_from_src(path: &Path, src: &str) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    if let Some(pkg) = extract_java_kotlin_package(src) {
        Some(format!("{pkg}.{stem}"))
    } else {
        Some(stem.to_string())
    }
}

fn is_python_test_filename(file_name: &str) -> bool {
    (file_name.starts_with("test_") && file_name.ends_with(".py"))
        || file_name.ends_with("_test.py")
}

fn is_jvm_test_stem(stem: &str) -> bool {
    stem.ends_with("Test")
        || stem.ends_with("Tests")
        || stem.ends_with("IT")
        || stem.ends_with("Spec")
}

/// Whether a scanned file is test source (as opposed to production/main source).
fn is_test_source(rel_file: &str, lang: Lang) -> bool {
    let slashed = format!("/{rel_file}");
    if ["/src/test/", "/test/", "/tests/", "/src/androidTest/", "/src/integrationTest/", "/src/testFixtures/"]
        .iter()
        .any(|seg| slashed.contains(seg))
    {
        return true;
    }
    let file_name = rel_file.rsplit('/').next().unwrap_or(rel_file);
    match lang {
        Lang::Python => is_python_test_filename(file_name) || file_name == "conftest.py",
        Lang::Java | Lang::Kotlin => {
            let stem = file_name.split('.').next().unwrap_or(file_name);
            is_jvm_test_stem(stem) || stem.ends_with("TestCase")
        }
    }
}

/// Most test targets suggested for one production file.
const MAX_REACHING_TESTS: usize = 3;

fn runtime_of(lang: Lang) -> &'static str {
    match lang {
        Lang::Python => "python",
        Lang::Java | Lang::Kotlin => "jvm",
    }
}

/// Runnable target for a test file: the JVM class FQN or the Python file path.
fn test_target_for(rel_file: &str, path: &Path, lang: Lang, src: &str) -> String {
    match lang {
        Lang::Python => rel_file.to_string(),
        Lang::Java | Lang::Kotlin => {
            jvm_target_from_src(path, src).unwrap_or_else(|| rel_file.to_string())
        }
    }
}

/// Call `f` for every identifier token in `src`.
fn for_each_identifier(src: &str, mut f: impl FnMut(&str)) {
    let bytes = src.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if is_ident_char(bytes[i]) && !bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && is_ident_char(bytes[i]) {
                i += 1;
            }
            f(&src[start..i]);
        } else {
            i += 1;
        }
    }
}

struct IndexedTest {
    lang: Lang,
    stem: String,
    target: String,
    /// Identifiers (length >= 3) the test source mentions.
    words: HashSet<String>,
}

/// Test files of the scanned tree, and which production simple names (class or module
/// names) each one mentions: a cheap textual "this test reaches that class" relation.
struct TestIndex {
    tests: Vec<IndexedTest>,
    /// Production file stem -> indices into `tests` whose source mentions it.
    mentions: BTreeMap<String, BTreeSet<usize>>,
}

impl TestIndex {
    fn build(files: &[(String, PathBuf, Lang)]) -> Self {
        let production_stems: BTreeSet<&str> = files
            .iter()
            .filter(|(rel, _, lang)| !is_test_source(rel, *lang))
            .filter_map(|(_, path, _)| path.file_stem().and_then(|s| s.to_str()))
            .filter(|stem| stem.len() >= 3 && !stem.starts_with("__"))
            .collect();
        let mut tests = Vec::new();
        let mut mentions: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();
        for (rel, path, lang) in files {
            if !is_test_source(rel, *lang) {
                continue;
            }
            let Ok(bytes) = fs::read(path) else {
                continue;
            };
            let src = String::from_utf8_lossy(&bytes);
            let idx = tests.len();
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string();
            let mut words = HashSet::new();
            for_each_identifier(&src, |word| {
                if word != stem && production_stems.contains(word) {
                    mentions.entry(word.to_string()).or_default().insert(idx);
                }
                if word.len() >= 3 && !words.contains(word) {
                    words.insert(word.to_string());
                }
            });
            tests.push(IndexedTest {
                lang: *lang,
                target: test_target_for(rel, path, *lang, &src),
                stem,
                words,
            });
        }
        TestIndex { tests, mentions }
    }

    /// Tests that reach production file `stem`: name matches (`FooTest`, `test_foo.py`)
    /// first, then tests whose source mentions the name; same runtime only, at most `cap`.
    /// With `member` (the method/field enclosing a finding), mention-only tests that also
    /// name that member are preferred over ones that merely use another part of the class.
    fn referencing_tests(
        &self,
        stem: &str,
        lang: Lang,
        member: Option<&str>,
        cap: usize,
    ) -> Vec<&IndexedTest> {
        let name_match = |t: &IndexedTest| match t.lang {
            Lang::Python => t.stem == format!("test_{stem}") || t.stem == format!("{stem}_test"),
            Lang::Java | Lang::Kotlin => ["Test", "Tests", "IT", "Spec", "TestCase"]
                .iter()
                .any(|suffix| t.stem == format!("{stem}{suffix}")),
        };
        let mut out: Vec<usize> = (0..self.tests.len())
            .filter(|&i| runtime_of(self.tests[i].lang) == runtime_of(lang) && name_match(&self.tests[i]))
            .collect();
        if let Some(set) = self.mentions.get(stem) {
            let mentioning: Vec<usize> = set
                .iter()
                .copied()
                .filter(|&i| runtime_of(self.tests[i].lang) == runtime_of(lang) && !out.contains(&i))
                .collect();
            let naming_member: Vec<usize> = match member {
                Some(m) if m.len() >= 3 => mentioning
                    .iter()
                    .copied()
                    .filter(|&i| self.tests[i].words.contains(m))
                    .collect(),
                _ => Vec::new(),
            };
            out.extend(if naming_member.is_empty() { mentioning } else { naming_member });
        }
        out.truncate(cap);
        out.into_iter().map(|i| &self.tests[i]).collect()
    }

    /// For Python production code no test names: the whole `tests/` (or `test/`) directory,
    /// which `rewind check --runtime python` runs as a pytest suite.
    fn python_dir_fallback(&self, root: &Path, lang: Lang) -> Option<String> {
        if lang != Lang::Python {
            return None;
        }
        ["tests", "test"]
            .iter()
            .find(|d| root.join(d).is_dir())
            .map(|d| format!("{d}/"))
    }
}

/// Weight a finding by where it lives: scope-sensitive kinds (wall clock, default zone and
/// locale, reflection order, sleep, unseeded random) in production code only matter when a test
/// reaches them, and are `low` when no scanned test does. Scores set by a detector (global
/// mutations, singleton demotions, port constants) are kept.
fn grade_for_scope(f: &mut ScanFinding, test_source: bool, reached_note: Option<&str>) {
    f.scope = if test_source { "test" } else { "main" }.to_string();
    let base = f.kind.base_score();
    if !test_source && f.score == base {
        if f.kind.is_scope_sensitive() {
            match reached_note {
                Some(note) => {
                    f.score = 60 + (base - 60) / 2;
                    f.message.push_str(note);
                }
                None => {
                    f.score = base / 2;
                    f.message.push_str(" (production code; no scanned test references it)");
                }
            }
        } else if f.kind == SmellKind::StaticMutableCollection {
            f.score = 78;
        }
    }
    f.severity = severity_for_score(f.score).to_string();
}

/// `(file, line)` of a finding -> (runtime, test targets that exercise it).
type NextSources = BTreeMap<(String, u32), (&'static str, Vec<String>)>;

/// Name of the method/function enclosing line `idx` (or of the field declared on it), used to
/// prefer tests that call that member. Searches upward at most 300 lines.
fn enclosing_member(lines: &[&str], idx: usize, lang: Lang) -> Option<String> {
    const NOT_METHODS: [&str; 14] = [
        "if", "for", "while", "switch", "catch", "synchronized", "return", "new", "super", "this",
        "else", "try", "throw", "assert",
    ];
    let trailing_ident = |s: &str| -> String {
        let s = s.trim_end();
        let start = s
            .rfind(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
            .map(|i| i + 1)
            .unwrap_or(0);
        s[start..].to_string()
    };
    let first = lines.get(idx)?.trim();
    // A static field declared on the finding's own line (`static final List ITEMS = ...`).
    if lang == Lang::Java && contains_word(first, "static") {
        if let Some(eq) = first.find('=') {
            if first.find('(').map_or(true, |p| eq < p) && !first[..eq].ends_with(['=', '!', '<', '>']) {
                let name = trailing_ident(&first[..eq]);
                if !name.is_empty() && first[..eq].trim().contains(char::is_whitespace) {
                    return Some(name);
                }
            }
        }
    }
    for i in (idx.saturating_sub(300)..=idx).rev() {
        let line = lines.get(i)?.trim();
        let decl = match lang {
            Lang::Python => line.strip_prefix("def ").or_else(|| line.strip_prefix("async def ")),
            Lang::Kotlin => line.find("fun ").map(|p| &line[p + 4..]),
            Lang::Java => None,
        };
        if let Some(rest) = decl {
            let name: String = rest
                .trim_start()
                .split('(')
                .next()
                .unwrap_or("")
                .rsplit('.')
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            if !name.is_empty() {
                return Some(name);
            }
            continue;
        }
        if lang == Lang::Java {
            let Some(paren) = line.find('(') else {
                continue;
            };
            let prefix = line[..paren].trim_end();
            if line.ends_with(';') || prefix.contains('=') || !prefix.contains(char::is_whitespace) {
                continue;
            }
            let name = trailing_ident(prefix);
            if !name.is_empty() && !NOT_METHODS.contains(&name.as_str()) && !prefix.ends_with('.') {
                return Some(name);
            }
        }
    }
    None
}

/// Group the non-low findings into runnable test targets (ranked by their best finding).
fn build_next_checks(findings: &[ScanFinding], sources: &NextSources) -> Vec<ScanNextCheck> {
    let mut checks: Vec<ScanNextCheck> = Vec::new();
    for f in findings.iter().filter(|f| !f.is_low()) {
        let Some((runtime, targets)) = sources.get(&(f.file.clone(), f.line)) else {
            continue;
        };
        for target in targets {
            match checks.iter_mut().find(|c| &c.target == target) {
                Some(c) => {
                    if !c.kinds.contains(&f.kind) {
                        c.kinds.push(f.kind);
                    }
                }
                None => checks.push(ScanNextCheck {
                    target: target.clone(),
                    runtime: runtime.to_string(),
                    kinds: vec![f.kind],
                }),
            }
        }
    }
    checks
}

fn push_finding(
    findings: &mut Vec<ScanFinding>,
    kind: SmellKind,
    rel_file: &str,
    line: u32,
    lang: Lang,
    snippet: &str,
    message: impl Into<String>,
    suggested_target: &Option<String>,
) {
    push_finding_scored(
        findings,
        kind,
        kind.base_score(),
        rel_file,
        line,
        lang,
        snippet,
        message,
        suggested_target,
    );
}

#[allow(clippy::too_many_arguments)]
fn push_finding_scored(
    findings: &mut Vec<ScanFinding>,
    kind: SmellKind,
    score: u32,
    rel_file: &str,
    line: u32,
    lang: Lang,
    snippet: &str,
    message: impl Into<String>,
    suggested_target: &Option<String>,
) {
    findings.push(ScanFinding {
        kind,
        severity: severity_for_score(score).to_string(),
        score,
        file: rel_file.to_string(),
        line,
        language: lang.as_str().to_string(),
        snippet: snippet.trim().to_string(),
        message: message.into(),
        suggested_target: suggested_target.clone(),
        scope: String::new(),
    });
}

fn scan_kotlin_mutable_statics(
    no_strings: &str,
    raw_lines: &[&str],
    rel_file: &str,
    suggested_target: &Option<String>,
    findings: &mut Vec<ScanFinding>,
) {
    let static_lines = kotlin_static_decl_lines(no_strings);
    let lines: Vec<&str> = no_strings.lines().collect();
    for (idx, line) in lines.iter().enumerate() {
        if !static_lines.get(idx).copied().unwrap_or(false) {
            continue;
        }
        let trimmed = line.trim();
        let Some((keyword, annotations)) = kotlin_decl_keyword(trimmed) else {
            continue;
        };
        let line_no = (idx + 1) as u32;
        let raw_line = raw_lines.get(idx).copied().unwrap_or(trimmed);
        if let Some(msg) = detect_shared_date_format(trimmed, Lang::Kotlin) {
            let hit = Hit::new(msg);
            push_hit(findings, SmellKind::SharedDateFormat, hit, rel_file, line_no, Lang::Kotlin, raw_line, suggested_target);
            continue;
        }
        if keyword == "val" {
            let mut init = trimmed.split_once('=').map(|(_, rhs)| rhs.trim()).unwrap_or("");
            if trimmed.ends_with('=') {
                init = lines.get(idx + 1).copied().unwrap_or("").trim();
            }
            if !init.is_empty() && creates_mutable_collection(init, Lang::Kotlin) {
                let name = trimmed
                    .split_once("val")
                    .map(|(_, rest)| rest.trim_start())
                    .unwrap_or("")
                    .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                    .next()
                    .unwrap_or("");
                let hit = Hit::new(format!(
                    "Top-level or singleton mutable collection `{name}` keeps entries across tests (order-dependent test polluter)"
                ));
                push_hit(findings, SmellKind::StaticMutableCollection, hit, rel_file, line_no, Lang::Kotlin, raw_line, suggested_target);
            }
            continue;
        }
        let (score, msg) = if annotations.iter().any(|a| a == "Volatile") {
            (
                LOW_SHARED_STATE_SCORE,
                "Top-level or singleton `@Volatile var`: shared state, rarely test pollution",
            )
        } else {
            (
                SmellKind::MutableStaticField.base_score(),
                "Mutable top-level or singleton `var` leaks state across tests",
            )
        };
        push_finding_scored(
            findings,
            SmellKind::MutableStaticField,
            score,
            rel_file,
            line_no,
            Lang::Kotlin,
            raw_line,
            msg,
            suggested_target,
        );
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum KtScope {
    File,
    Object,
    Class,
    Function,
    Block,
}

/// For each line of comment/string-stripped Kotlin, whether the line starts at a statically
/// scoped declaration position: top level, or directly inside an `object` / `companion object`
/// body, and outside any parameter list. Class bodies, constructor parameter lists, function
/// bodies, lambdas and anonymous `object :` expressions are instance/local scope.
fn kotlin_static_decl_lines(no_strings: &str) -> Vec<bool> {
    let mut out = Vec::new();
    let mut stack: Vec<KtScope> = vec![KtScope::File];
    let mut paren = 0i32;
    let mut pending: Option<KtScope> = None;
    let mut prev_word = String::new();

    for line in no_strings.lines() {
        let top = *stack.last().unwrap_or(&KtScope::File);
        out.push(paren == 0 && matches!(top, KtScope::File | KtScope::Object));

        let chars: Vec<char> = line.chars().collect();
        let mut i = 0usize;
        while i < chars.len() {
            let c = chars[i];
            if c.is_alphanumeric() || c == '_' {
                let start = i;
                while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                    i += 1;
                }
                let word: String = chars[start..i].iter().collect();
                let member_ref = start >= 1 && matches!(chars[start - 1], '.' | ':' | '@');
                if paren == 0 && !member_ref {
                    match word.as_str() {
                        "class" | "interface" => pending = Some(KtScope::Class),
                        "object" => {
                            let next = chars[i..].iter().find(|c| !c.is_whitespace());
                            let named = prev_word == "companion"
                                || next.is_some_and(|c| c.is_alphabetic() || *c == '_');
                            pending = Some(if named { KtScope::Object } else { KtScope::Block });
                        }
                        "fun" => pending = Some(KtScope::Function),
                        "init" | "get" | "set" | "constructor" if pending.is_none() => {
                            pending = Some(KtScope::Function)
                        }
                        "val" | "var" => pending = None,
                        _ => {}
                    }
                }
                prev_word = word;
                continue;
            }
            match c {
                '(' | '[' => paren += 1,
                ')' | ']' => paren = (paren - 1).max(0),
                '{' => stack.push(pending.take().unwrap_or(KtScope::Block)),
                '}' => {
                    if stack.len() > 1 {
                        stack.pop();
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }
    out
}

/// For a Kotlin line, the declaration keyword (`val`/`var`) after leading annotations and
/// modifiers, plus the simple names of the annotations seen.
fn kotlin_decl_keyword(trimmed: &str) -> Option<(&'static str, Vec<String>)> {
    const MODIFIERS: [&str; 12] = [
        "private", "public", "internal", "protected", "override", "open", "lateinit", "const",
        "final", "abstract", "actual", "expect",
    ];
    let mut annotations = Vec::new();
    let mut rest = trimmed;
    loop {
        rest = rest.trim_start();
        if let Some(after) = rest.strip_prefix('@') {
            let end = after
                .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.' || c == ':'))
                .unwrap_or(after.len());
            let name = after[..end].rsplit(['.', ':']).next().unwrap_or("").to_string();
            annotations.push(name);
            rest = &after[end..];
            if rest.starts_with('(') {
                let close = rest.find(')')?;
                rest = &rest[close + 1..];
            }
            continue;
        }
        let word: String = rest.chars().take_while(|c| c.is_alphanumeric()).collect();
        if MODIFIERS.contains(&word.as_str()) {
            rest = &rest[word.len()..];
            continue;
        }
        let right_ok = rest[word.len()..].starts_with(|c: char| c.is_whitespace());
        return match word.as_str() {
            "var" if right_ok => Some(("var", annotations)),
            "val" if right_ok => Some(("val", annotations)),
            _ => None,
        };
    }
}

/// Keep one finding per `(file, line, kind)` (the highest-scoring one), then rank by
/// descending score with a deterministic `(file, line, kind)` tie-break.
fn dedupe_and_rank(findings: &mut Vec<ScanFinding>) {
    findings.sort_by(|a, b| {
        (&a.file, a.line, a.kind, Reverse(a.score)).cmp(&(&b.file, b.line, b.kind, Reverse(b.score)))
    });
    findings.dedup_by(|later, earlier| {
        later.file == earlier.file && later.line == earlier.line && later.kind == earlier.kind
    });
    findings.sort_by(|a, b| {
        (Reverse(a.score), &a.file, a.line, a.kind).cmp(&(Reverse(b.score), &b.file, b.line, b.kind))
    });
}

/// Recursively scan `root` for Java, Kotlin, and Python flakiness smells.
pub fn scan_directory(root: &Path) -> Result<ScanReport> {
    if !root.exists() {
        bail!("scan root does not exist: {}", root.display());
    }

    let mut files = Vec::new();
    for entry in WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| !is_skipped_dir(e))
    {
        let entry = entry.with_context(|| format!("failed walking {}", root.display()))?;
        if !entry.file_type().is_file() {
            continue;
        }
        if let Some(lang) = Lang::from_path(entry.path()) {
            let path = entry.into_path();
            let rel_path = path.strip_prefix(root).unwrap_or(&path);
            let rel_file = rel_path.to_string_lossy().replace('\\', "/");
            files.push((rel_file, path, lang));
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let files_scanned = files.len();
    let index = TestIndex::build(&files);
    let mut findings = Vec::new();
    let mut next_sources: NextSources = BTreeMap::new();

    for (rel_file_ref, path, lang) in &files {
        let lang = *lang;
        let rel_file = rel_file_ref.clone();
        let bytes = fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
        let src = String::from_utf8_lossy(&bytes).into_owned();
        let test_source = is_test_source(&rel_file, lang);
        let file_stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        // Test files point at themselves; production files at the tests that reference them.
        let own_target = test_source.then(|| test_target_for(&rel_file, path, lang, &src));
        let reaching: Vec<String> = if test_source {
            Vec::new()
        } else {
            index
                .referencing_tests(file_stem, lang, None, MAX_REACHING_TESTS)
                .into_iter()
                .map(|t| t.target.clone())
                .collect()
        };
        let suggested_target = own_target
            .clone()
            .or_else(|| reaching.first().cloned())
            .or_else(|| index.python_dir_fallback(root, lang));
        let first_finding = findings.len();

        let (no_comments, no_strings) = match lang {
            Lang::Java => strip_c_style_comments(&src, false),
            Lang::Kotlin => strip_c_style_comments(&src, true),
            Lang::Python => strip_python_comments(&src),
        };

        let raw_lines: Vec<&str> = src.lines().collect();
        let no_comment_lines: Vec<&str> = no_comments.lines().collect();
        let no_string_lines: Vec<&str> = no_strings.lines().collect();
        let mut java_ctx: Option<JavaFileCtx> = None;

        for (idx, code_line) in no_string_lines.iter().enumerate() {
            let line_no = (idx + 1) as u32;
            let raw_line = raw_lines.get(idx).copied().unwrap_or(code_line);
            let comment_stripped_line = no_comment_lines.get(idx).copied().unwrap_or(code_line);

            if let Some(msg) = detect_sleep(code_line, lang) {
                push_finding(
                    &mut findings,
                    SmellKind::Sleep,
                    &rel_file,
                    line_no,
                    lang,
                    raw_line,
                    msg,
                    &suggested_target,
                );
            }
            if let Some(msg) = detect_unseeded_random(code_line, lang) {
                push_finding(
                    &mut findings,
                    SmellKind::UnseededRandom,
                    &rel_file,
                    line_no,
                    lang,
                    raw_line,
                    msg,
                    &suggested_target,
                );
            }
            if let Some((port, assignment)) = detect_hardcoded_port(comment_stripped_line) {
                // A bare production constant (`static final int DEFAULT_PORT = 4560;`) is not a
                // bind site; only bind/connect sites and test-code values collide.
                let (score, msg) = if assignment
                    && !test_source
                    && is_constant_declaration(comment_stripped_line, lang)
                {
                    (
                        LOW_SHARED_STATE_SCORE,
                        format!("Port constant {port} (not itself a bind site; binding it can collide)"),
                    )
                } else {
                    (
                        SmellKind::HardcodedPort.base_score(),
                        format!("Hardcoded port {port} can collide across parallel runs (use ephemeral port 0)"),
                    )
                };
                push_finding_scored(
                    &mut findings,
                    SmellKind::HardcodedPort,
                    score,
                    &rel_file,
                    line_no,
                    lang,
                    raw_line,
                    msg,
                    &suggested_target,
                );
            }
            // One finding per line for temp paths: the specific `fixed_temp_file` wins over
            // the generic `absolute_path`.
            let abs_prefix = detect_absolute_path(comment_stripped_line);
            if let Some(hit) = detect_fixed_temp_file(comment_stripped_line, lang) {
                push_hit(&mut findings, SmellKind::FixedTempFile, hit, &rel_file, line_no, lang, raw_line, &suggested_target);
            } else if let Some(prefix @ ("/tmp/" | "/var/tmp/")) = abs_prefix {
                let hit = Hit::new(format!(
                    "Fixed file name under '{prefix}' collides across parallel/repeated runs (use createTempFile / @TempDir / tmp_path)"
                ));
                push_hit(&mut findings, SmellKind::FixedTempFile, hit, &rel_file, line_no, lang, raw_line, &suggested_target);
            } else if let Some(prefix) = abs_prefix {
                push_finding(
                    &mut findings,
                    SmellKind::AbsolutePath,
                    &rel_file,
                    line_no,
                    lang,
                    raw_line,
                    format!("Hardcoded absolute path prefix '{prefix}' breaks hermetic isolation"),
                    &suggested_target,
                );
            }
            let line_hits = [
                (SmellKind::WallClock, detect_wall_clock(code_line, lang)),
                (SmellKind::DefaultTimezone, detect_default_timezone(code_line, lang)),
                (
                    SmellKind::DefaultLocale,
                    detect_default_locale(code_line, comment_stripped_line, lang),
                ),
                (SmellKind::ReflectionOrder, detect_reflection_order(code_line, lang)),
            ];
            for (kind, hit) in line_hits {
                if let Some(hit) = hit {
                    push_hit(&mut findings, kind, hit, &rel_file, line_no, lang, raw_line, &suggested_target);
                }
            }
            match lang {
                Lang::Java => {
                    let mut specific_static = false;
                    if let Some((name, msg)) = detect_java_static_mutable_collection(
                        code_line,
                        no_string_lines.get(idx + 1).copied(),
                    ) {
                        specific_static = true;
                        let ctx = java_ctx.get_or_insert_with(|| JavaFileCtx::new(&no_strings));
                        // A private production table filled only in `static {}` is a constant.
                        if !test_source
                            && contains_word(code_line, "private")
                            && ctx.mutations_after_init(&name) == 0
                        {
                            push_finding_scored(
                                &mut findings,
                                SmellKind::StaticMutableCollection,
                                LOW_SHARED_STATE_SCORE,
                                &rel_file,
                                line_no,
                                lang,
                                raw_line,
                                format!("Private static collection `{name}` is only filled during class init: effectively immutable (wrap it unmodifiable)"),
                                &suggested_target,
                            );
                        } else {
                            push_hit(&mut findings, SmellKind::StaticMutableCollection, Hit::new(msg), &rel_file, line_no, lang, raw_line, &suggested_target);
                        }
                    }
                    if let Some(msg) = detect_shared_date_format(code_line, Lang::Java) {
                        specific_static = true;
                        push_hit(&mut findings, SmellKind::SharedDateFormat, Hit::new(msg), &rel_file, line_no, lang, raw_line, &suggested_target);
                    }
                    let ctx = java_ctx.get_or_insert_with(|| JavaFileCtx::new(&no_strings));
                    if specific_static {
                        // already reported as the more specific kind
                    } else if let Some((score, msg)) =
                        grade_java_mutable_static(code_line, ctx, test_source)
                    {
                        push_finding_scored(
                            &mut findings,
                            SmellKind::MutableStaticField,
                            score,
                            &rel_file,
                            line_no,
                            lang,
                            raw_line,
                            msg,
                            &suggested_target,
                        );
                    }
                }
                Lang::Python
                    if !is_python_docs_conf_path(&rel_file)
                        && detect_python_mutable_global(code_line) =>
                {
                    push_finding(
                        &mut findings,
                        SmellKind::MutableStaticField,
                        &rel_file,
                        line_no,
                        lang,
                        raw_line,
                        "Mutable module-level global state leaks across tests",
                        &suggested_target,
                    );
                }
                _ => {}
            }
        }

        if lang == Lang::Kotlin {
            scan_kotlin_mutable_statics(
                &no_strings,
                &raw_lines,
                &rel_file,
                &suggested_target,
                &mut findings,
            );
        }

        for f in &mut findings[first_finding..] {
            // Per finding, prefer tests that name the enclosing method/field, not just the class.
            let targets: Vec<String> = match &own_target {
                Some(t) => vec![t.clone()],
                None if !reaching.is_empty() => {
                    let member =
                        enclosing_member(&no_string_lines, f.line.saturating_sub(1) as usize, lang);
                    index
                        .referencing_tests(file_stem, lang, member.as_deref(), MAX_REACHING_TESTS)
                        .into_iter()
                        .map(|t| t.target.clone())
                        .collect()
                }
                None => index.python_dir_fallback(root, lang).into_iter().collect(),
            };
            let reached_note = if reaching.is_empty() {
                None
            } else {
                targets.first().map(|t| format!(" (reached from test {t})"))
            };
            grade_for_scope(f, test_source, reached_note.as_deref());
            if let Some(t) = targets.first() {
                f.suggested_target = Some(t.clone());
            }
            next_sources.insert((rel_file.clone(), f.line), (runtime_of(lang), targets));
        }
    }

    dedupe_and_rank(&mut findings);

    let mut counts_by_kind = BTreeMap::new();
    let mut counts_by_severity = BTreeMap::new();
    for f in &findings {
        *counts_by_kind.entry(f.kind.as_str().to_string()).or_insert(0) += 1;
        *counts_by_severity.entry(f.severity.clone()).or_insert(0) += 1;
    }
    let next_checks = build_next_checks(&findings, &next_sources);
    let next_targets = next_checks.iter().map(|c| c.target.clone()).collect();

    Ok(ScanReport {
        root: root.display().to_string(),
        files_scanned,
        findings,
        counts_by_kind,
        counts_by_severity,
        next_targets,
        next_checks,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn scans_java_kotlin_python_and_ignores_comments_seeded_random_port_zero_and_skipped_dirs() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        // Ignored build/git directories must be skipped.
        fs::create_dir_all(root.join("build/generated")).unwrap();
        fs::write(
            root.join("build/generated/Ignored.java"),
            "public class Ignored { static int x = 1; void f() { Thread.sleep(10); } }\n",
        )
        .unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join(".git/hook.py"), "import time\ntime.sleep(5)\n").unwrap();

        // Java file with positive smells + negative cases (comments, seeded Random, port 0, static final).
        fs::create_dir_all(root.join("src/test/java/com/example")).unwrap();
        fs::write(
            root.join("src/test/java/com/example/FlakyTest.java"),
            r#"package com.example;
import java.util.*;
import java.net.ServerSocket;

public class FlakyTest {
    private static final int GOOD_CONST = 42;
    private static int badCounter = 0;

    // Thread.sleep(50);
    /* new Random();
       "/tmp/commented" */
    public void testSomething() throws Exception {
        Thread.sleep(25);
        Random seeded = new Random(42);
        Random unseeded = new Random();
        ServerSocket ephemeral = new ServerSocket(0);
        ServerSocket fixed = new ServerSocket(8080);
        String p = "/tmp/cache.bin";
    }
}
"#,
        )
        .unwrap();

        // Kotlin file
        fs::create_dir_all(root.join("src/test/kotlin/com/example")).unwrap();
        fs::write(
            root.join("src/test/kotlin/com/example/KtTest.kt"),
            r#"package com.example
class KtTest {
    companion object {
        var sharedState: String = ""
        val constantVal: String = "ok"
    }
    fun run() {
        val url = "http://127.0.0.1:9090/api"
        val zero = "http://127.0.0.1:0/api"
        // Thread.sleep(100)
        Thread.sleep(10)
    }
}
"#,
        )
        .unwrap();

        // Python file
        fs::create_dir_all(root.join("tests")).unwrap();
        fs::write(
            root.join("tests/test_py.py"),
            r#"import random
import time

CACHE = {}
CONST_NUM = 10

def test_good():
    # time.sleep(1)
    # random.random()
    rng = random.Random(42)
    port = 0
    return rng.random(), port

def test_bad():
    time.sleep(0.05)
    x = random.random()
    data_path = "/Users/dev/secret"
    port = 5432
"#,
        )
        .unwrap();

        let report = scan_directory(root).unwrap();
        assert_eq!(report.files_scanned, 3);

        // Java findings: badCounter (MutableStaticField), Thread.sleep(25) (Sleep),
        // new Random() (UnseededRandom), new ServerSocket(8080) (HardcodedPort), "/tmp/cache.bin" (AbsolutePath)
        let java_findings: Vec<&ScanFinding> = report
            .findings
            .iter()
            .filter(|f| f.file.ends_with("FlakyTest.java"))
            .collect();
        assert_eq!(java_findings.len(), 5, "java findings: {java_findings:#?}");
        assert!(java_findings.iter().all(|f| f.suggested_target.as_deref() == Some("com.example.FlakyTest")));

        // Kotlin findings: sharedState (MutableStaticField), 127.0.0.1:9090 (HardcodedPort), Thread.sleep(10) (Sleep)
        let kt_findings: Vec<&ScanFinding> = report
            .findings
            .iter()
            .filter(|f| f.file.ends_with("KtTest.kt"))
            .collect();
        assert_eq!(kt_findings.len(), 3, "kt findings: {kt_findings:#?}");

        // Python findings: CACHE = {} (MutableStaticField), time.sleep(0.05) (Sleep),
        // random.random() (UnseededRandom), "/Users/dev/secret" (AbsolutePath), port = 5432 (HardcodedPort)
        let py_findings: Vec<&ScanFinding> = report
            .findings
            .iter()
            .filter(|f| f.file.ends_with("test_py.py"))
            .collect();
        assert_eq!(py_findings.len(), 5, "py findings: {py_findings:#?}");

        assert!(!report.next_targets.is_empty());
        assert!(report.next_targets.contains(&"com.example.FlakyTest".to_string()));
        assert!(report.next_targets.contains(&"tests/test_py.py".to_string()));
    }

    #[test]
    fn java_import_static_and_package_are_not_flagged_as_mutable_static_field() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src/test/java/com/example")).unwrap();
        fs::write(
            root.join("src/test/java/com/example/StaticImportTest.java"),
            r#"package com.example;
import static org.junit.jupiter.api.Assertions.*;
import static java.lang.Math.max;

public class StaticImportTest {
    private static int badCounter = 0;
}
"#,
        )
        .unwrap();

        let report = scan_directory(root).unwrap();
        let mutable_statics: Vec<&ScanFinding> = report
            .findings
            .iter()
            .filter(|f| f.kind == SmellKind::MutableStaticField)
            .collect();
        assert_eq!(mutable_statics.len(), 1, "findings: {mutable_statics:#?}");
        assert!(mutable_statics[0].snippet.contains("badCounter"));
    }

    #[test]
    fn maps_library_and_main_findings_to_matching_test_targets() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        // Python library file with matching tests/test_metrics.py and unrelated tests/test_suite.py
        fs::create_dir_all(root.join("prometheus_client")).unwrap();
        fs::create_dir_all(root.join("src/lib")).unwrap();
        fs::create_dir_all(root.join("tests")).unwrap();
        fs::write(
            root.join("prometheus_client/metrics.py"),
            "import time\ntime.sleep(0.05)\n",
        )
        .unwrap();
        fs::write(
            root.join("src/lib/worker.py"),
            "import random\nx = random.random()\n",
        )
        .unwrap();
        fs::write(
            root.join("tests/test_metrics.py"),
            "def test_metrics():\n    assert True\n",
        )
        .unwrap();
        fs::write(
            root.join("tests/test_suite.py"),
            "def test_suite():\n    assert True\n",
        )
        .unwrap();

        // Java main file with matching src/test/java/com/acme/FooTest.java
        fs::create_dir_all(root.join("src/main/java/com/acme")).unwrap();
        fs::create_dir_all(root.join("src/test/java/com/acme")).unwrap();
        fs::write(
            root.join("src/main/java/com/acme/Foo.java"),
            r#"package com.acme;
public class Foo {
    public void run() throws Exception {
        Thread.sleep(10);
    }
}
"#,
        )
        .unwrap();
        fs::write(
            root.join("src/test/java/com/acme/FooTest.java"),
            r#"package com.acme;
public class FooTest {
    public void testFoo() {}
}
"#,
        )
        .unwrap();

        let report = scan_directory(root).unwrap();

        let metrics_finding = report
            .findings
            .iter()
            .find(|f| f.file == "prometheus_client/metrics.py")
            .expect("expected metrics.py finding");
        assert_eq!(
            metrics_finding.suggested_target.as_deref(),
            Some("tests/test_metrics.py")
        );

        let worker_finding = report
            .findings
            .iter()
            .find(|f| f.file == "src/lib/worker.py")
            .expect("expected worker.py finding");
        // No test names or mentions `worker`: production-only unseeded random is low, and the
        // only runnable suggestion is the whole Python test directory.
        assert_eq!(worker_finding.severity, "low");
        assert_eq!(worker_finding.suggested_target.as_deref(), Some("tests/"));

        let foo_finding = report
            .findings
            .iter()
            .find(|f| f.file == "src/main/java/com/acme/Foo.java")
            .expect("expected Foo.java finding");
        assert_eq!(
            foo_finding.suggested_target.as_deref(),
            Some("com.acme.FooTest")
        );

        // next_targets must be deduplicated and preserve score-ranked order:
        // Sleep (90) on metrics.py and Foo.java before UnseededRandom (80) on worker.py.
        assert_eq!(
            report.next_targets,
            vec![
                "tests/test_metrics.py".to_string(),
                "com.acme.FooTest".to_string(),
            ]
        );
    }

    #[test]
    fn maps_python_library_to_tests_dir_when_tests_dir_has_no_test_files() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        fs::create_dir_all(root.join("src/pkg")).unwrap();
        fs::create_dir_all(root.join("tests")).unwrap();
        fs::write(
            root.join("src/pkg/runner.py"),
            "CACHE = {}\n",
        )
        .unwrap();

        let report = scan_directory(root).unwrap();
        assert_eq!(report.next_targets, vec!["tests/".to_string()]);
    }

    fn scan_files(files: &[(&str, &str)]) -> ScanReport {
        let dir = tempdir().unwrap();
        for (rel, body) in files {
            let path = dir.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        }
        scan_directory(dir.path()).unwrap()
    }

    fn findings_of<'a>(report: &'a ScanReport, kind: SmellKind) -> Vec<&'a ScanFinding> {
        report.findings.iter().filter(|f| f.kind == kind).collect()
    }

    #[test]
    fn kotlin_constructor_params_and_instance_properties_are_not_static() {
        // Lines taken from okhttp 4.12.0 (RealWebSocket.kt:64, Relay.kt:54, Cache.kt:300,
        // Hpack.kt:128/393, Platform.kt:178), which were all reported as mutable statics.
        let report = scan_files(&[(
            "okhttp3/RealWebSocket.kt",
            r#"package okhttp3
class RealWebSocket(
  private val taskRunner: TaskRunner,
  private var extensions: WebSocketExtensions?,
  private var minimumDeflateSize: Long
) : WebSocket {
  private var receivedPingCount = 0
  fun urls(): MutableIterator<String> {
    return object : MutableIterator<String> {
      private var nextUrl: String? = null
      override fun hasNext(): Boolean = false
    }
  }
}
class Relay private constructor(
  var file: RandomAccessFile?,
  var upstreamPos: Long,
)
object Hpack {
  val NAME_TO_FIRST_INDEX = nameToFirstIndex()
  class Reader @JvmOverloads constructor(
    source: Source,
    private var maxDynamicTableByteCount: Int = headerTableSizeSetting
  ) {
    private var nextHeaderIndex = 0
  }
  class Writer @JvmOverloads constructor(
    @JvmField var headerTableSizeSetting: Int = SETTINGS_HEADER_TABLE_SIZE,
  )
  var objectCounter = 0
}
open class Platform {
  companion object {
    @Volatile private var platform = findPlatform()
    var installed: Platform? = null
  }
}
var topLevelCounter = 0
"#,
        )]);
        let statics = findings_of(&report, SmellKind::MutableStaticField);
        let medium_plus: Vec<u32> = statics
            .iter()
            .filter(|f| f.severity != "low")
            .map(|f| f.line)
            .collect();
        // Only `object Hpack { var objectCounter }`, `companion object { var installed }` and
        // the top-level `var topLevelCounter` are real statics.
        assert_eq!(medium_plus, vec![30, 35, 38], "findings: {statics:#?}");
        let platform = statics.iter().find(|f| f.line == 34).expect("volatile companion var");
        assert_eq!(platform.severity, "low");
    }

    #[test]
    fn java_volatile_and_lazy_singletons_are_low_but_dcl_without_volatile_is_high() {
        let report = scan_files(&[
            (
                "src/main/java/seed/good/DclVolatile.java",
                "package seed.good;\npublic class DclVolatile {\n    private static volatile DclVolatile instance;\n    public static DclVolatile get() {\n        DclVolatile i = instance;\n        if (i == null) {\n            synchronized (DclVolatile.class) {\n                i = instance;\n                if (i == null) { instance = i = new DclVolatile(); }\n            }\n        }\n        return i;\n    }\n}\n",
            ),
            (
                "src/main/java/seed/good/HolderIdiom.java",
                "package seed.good;\npublic class HolderIdiom {\n    private static class H { static final HolderIdiom I = new HolderIdiom(); }\n    public static HolderIdiom get() { return H.I; }\n    private static HolderIdiom lazy;\n    public static synchronized HolderIdiom lazy() { if (lazy == null) lazy = new HolderIdiom(); return lazy; }\n}\n",
            ),
            (
                "src/main/java/seed/bad/DclNoVolatile.java",
                "package seed.bad;\npublic class DclNoVolatile {\n    private static DclNoVolatile instance;\n    public static DclNoVolatile get() {\n        if (instance == null) {\n            synchronized (DclNoVolatile.class) {\n                if (instance == null) { instance = new DclNoVolatile(); }\n            }\n        }\n        return instance;\n    }\n}\n",
            ),
            (
                "src/main/java/seed/bad/Registry.java",
                "package seed.bad;\npublic class Registry {\n    public static String mode = \"default\";\n    static int counter;\n    private static volatile boolean shutdownHookInstalled;\n}\n",
            ),
        ]);
        let by_file = |name: &str| -> Vec<(u32, String)> {
            findings_of(&report, SmellKind::MutableStaticField)
                .iter()
                .filter(|f| f.file.ends_with(name))
                .map(|f| (f.line, f.severity.clone()))
                .collect()
        };
        assert_eq!(by_file("DclVolatile.java"), vec![(3, "low".to_string())]);
        assert_eq!(by_file("HolderIdiom.java"), vec![(5, "low".to_string())]);
        assert_eq!(by_file("DclNoVolatile.java"), vec![(3, "high".to_string())]);
        let mut registry = by_file("Registry.java");
        registry.sort();
        assert_eq!(
            registry,
            vec![
                (3, "medium".to_string()),
                (4, "high".to_string()),
                (5, "low".to_string())
            ]
        );
    }

    #[test]
    fn port_constants_are_low_and_bind_sites_are_reported() {
        let report = scan_files(&[
            (
                "src/main/java/seed/good/Constants.java",
                "package seed.good;\npublic class Constants {\n    public static final int DEFAULT_PORT = 8080;\n    public static final int SYSLOG_PORT = 514;\n    void open() throws Exception { new java.net.ServerSocket(0, 50); }\n}\n",
            ),
            (
                "src/main/java/seed/bad/Ports.java",
                "package seed.bad;\npublic class Ports {\n    ServerSocket listen() throws IOException { return new ServerSocket(18080); }\n    void boot() { server.port(9090); channel.bind(7070); }\n}\n",
            ),
            (
                "src/test/java/seed/PortTest.java",
                "package seed;\npublic class PortTest {\n    private static final int PORT = 8081;\n}\n",
            ),
        ]);
        let ports: Vec<(String, u32, String)> = findings_of(&report, SmellKind::HardcodedPort)
            .iter()
            .map(|f| (f.file.rsplit('/').next().unwrap().to_string(), f.line, f.severity.clone()))
            .collect();
        let mut ports = ports;
        ports.sort();
        assert_eq!(
            ports,
            vec![
                ("Constants.java".to_string(), 3, "low".to_string()),
                ("Constants.java".to_string(), 4, "low".to_string()),
                ("PortTest.java".to_string(), 3, "medium".to_string()),
                ("Ports.java".to_string(), 3, "medium".to_string()),
                ("Ports.java".to_string(), 4, "medium".to_string()),
            ]
        );
    }

    #[test]
    fn dedupe_keeps_one_finding_per_file_line_kind() {
        let mk = |score: u32, line: u32| ScanFinding {
            kind: SmellKind::Sleep,
            severity: severity_for_score(score).to_string(),
            score,
            file: "A.java".to_string(),
            line,
            language: "java".to_string(),
            snippet: String::new(),
            message: String::new(),
            suggested_target: None,
            scope: "main".to_string(),
        };
        let mut findings = vec![mk(40, 3), mk(90, 3), mk(90, 4), mk(90, 3)];
        dedupe_and_rank(&mut findings);
        let got: Vec<(u32, u32)> = findings.iter().map(|f| (f.line, f.score)).collect();
        assert_eq!(got, vec![(3, 90), (4, 90)]);
    }

    fn kinds_at(report: &ScanReport, file_suffix: &str) -> Vec<(u32, SmellKind)> {
        let mut v: Vec<(u32, SmellKind)> = report
            .findings
            .iter()
            .filter(|f| f.file.ends_with(file_suffix))
            .map(|f| (f.line, f.kind))
            .collect();
        v.sort();
        v
    }

    #[test]
    fn new_smell_kinds_fire_on_hazards_and_not_on_clean_twins() {
        let bad = r#"package p;
public class BadTest {
    static final List<String> ITEMS = new ArrayList<>();
    private static final Map<String, Integer> CACHE =
        new java.util.concurrent.ConcurrentHashMap<>();
    private static final SimpleDateFormat FMT = new SimpleDateFormat("yyyy-MM-dd", Locale.ROOT);
    void t() throws Exception {
        long now = System.currentTimeMillis();
        LocalDate today = LocalDate.now();
        Date d = new Date();
        ZoneId z = ZoneId.systemDefault();
        TimeZone.setDefault(TimeZone.getTimeZone("UTC"));
        String up = name.toUpperCase();
        String s = String.format("%.2f", 3.14159);
        Locale.setDefault(Locale.FRANCE);
        Field[] fs = Pojo.class.getDeclaredFields();
        File f = new File(System.getProperty("java.io.tmpdir"), "fixed.dat");
        File g = new File("/tmp/fixed-name.txt");
        int h = Calendar.getInstance().get(Calendar.HOUR_OF_DAY);
        String n = NumberFormat.getInstance().format(1234.5);
    }
}
"#;
        let good = r#"package p;
public class GoodTest {
    static final List<String> NAMES = Collections.unmodifiableList(new ArrayList<>(SRC));
    static final List<String> FIXED = List.of("a", "b");
    static final Set<String> NONE = Collections.emptySet();
    static final String[] EMPTY = new String[0];
    static final ImmutableMap<String, Integer> M = ImmutableMap.of();
    private static final DateTimeFormatter DTF = DateTimeFormatter.ofPattern("yyyy");
    private static final ThreadLocal<SimpleDateFormat> TL = ThreadLocal.withInitial(() -> new SimpleDateFormat("yyyy", Locale.ROOT));
    private final Map<String, Integer> local = new HashMap<>();
    void t() throws Exception {
        long t0 = System.nanoTime();
        LocalDate today = LocalDate.now(clock);
        ZonedDateTime z = ZonedDateTime.now(ZoneOffset.UTC);
        Date d = new Date(1700000000000L);
        String up = name.toUpperCase(Locale.ROOT);
        String s = String.format(Locale.ROOT, "%.2f", 3.14159);
        String plain = String.format("%s=%d", k, v);
        Field[] fs = sortedFields(Pojo.class);
        Path p = Files.createTempFile("x", ".txt");
        SimpleDateFormat f = new SimpleDateFormat("yyyy", Locale.ROOT);
    }
}
"#;
        let report = scan_files(&[
            ("src/test/java/p/BadTest.java", bad),
            ("src/test/java/p/GoodTest.java", good),
        ]);
        assert_eq!(
            kinds_at(&report, "GoodTest.java"),
            Vec::<(u32, SmellKind)>::new(),
            "{:#?}",
            report.findings
        );
        use SmellKind::*;
        assert_eq!(
            kinds_at(&report, "BadTest.java"),
            vec![
                (3, StaticMutableCollection),
                (4, StaticMutableCollection),
                (6, SharedDateFormat),
                (8, WallClock),
                (9, WallClock),
                (10, WallClock),
                (11, DefaultTimezone),
                (12, DefaultTimezone),
                (13, DefaultLocale),
                (14, DefaultLocale),
                (15, DefaultLocale),
                (16, ReflectionOrder),
                (17, FixedTempFile),
                (18, FixedTempFile),
                (19, WallClock),
                (20, DefaultLocale),
            ]
        );
        let sev = |line: u32| {
            report
                .findings
                .iter()
                .find(|f| f.file.ends_with("BadTest.java") && f.line == line)
                .map(|f| (f.severity.clone(), f.scope.clone()))
                .unwrap()
        };
        assert_eq!(sev(12), ("high".to_string(), "test".to_string()));
        assert_eq!(sev(15).0, "high");
        assert_eq!(sev(8).0, "medium");
        assert_eq!(sev(3).0, "high");
    }

    #[test]
    fn kotlin_and_python_new_kinds() {
        let report = scan_files(&[
            (
                "src/main/kotlin/p/Registry.kt",
                "package p\nval ITEMS = mutableListOf<String>()\nobject Fmt {\n    val FMT = SimpleDateFormat(\"yyyy\")\n    val NAMES = listOf(\"a\")\n}\nclass Holder {\n    val local = mutableMapOf<String, Int>()\n}\nfun shout(s: String) = s.toUpperCase()\nfun calm(s: String) = s.uppercase()\n",
            ),
            (
                "tests/test_clock.py",
                "import datetime, time\n\ndef test_a():\n    a = datetime.datetime.now()\n    b = time.time()\n    c = datetime.datetime.now(datetime.timezone.utc)\n    d = time.monotonic()\n",
            ),
        ]);
        use SmellKind::*;
        assert_eq!(
            kinds_at(&report, "Registry.kt"),
            vec![
                (2, StaticMutableCollection),
                (4, SharedDateFormat),
                (4, DefaultTimezone),
                (10, DefaultLocale)
            ]
        );
        assert_eq!(kinds_at(&report, "test_clock.py"), vec![(4, WallClock), (5, WallClock)]);
    }

    #[test]
    fn production_findings_are_weighted_by_test_reachability() {
        let report = scan_files(&[
            (
                "src/main/java/p/Clocky.java",
                "package p;\npublic class Clocky {\n    static int year() { return LocalDate.now().getYear(); }\n    static void utc() { TimeZone.setDefault(TimeZone.getTimeZone(\"UTC\")); }\n    static final List<String> ITEMS = new ArrayList<>();\n}\n",
            ),
            (
                "src/main/java/p/Timer.java",
                "package p;\npublic class Timer {\n    void tick() throws Exception { Thread.sleep(10); long t = System.currentTimeMillis(); }\n}\n",
            ),
            (
                "src/test/java/p/YearTest.java",
                "package p;\npublic class YearTest {\n    void t() { assert Clocky.year() > 2000; }\n}\n",
            ),
        ]);
        let get = |file: &str, kind: SmellKind| {
            report
                .findings
                .iter()
                .find(|f| f.file.ends_with(file) && f.kind == kind)
                .unwrap_or_else(|| panic!("{file} {kind}: {:#?}", report.findings))
        };
        let wall = get("Clocky.java", SmellKind::WallClock);
        assert_eq!((wall.severity.as_str(), wall.scope.as_str()), ("medium", "main"));
        assert!(wall.message.contains("p.YearTest"), "{}", wall.message);
        assert_eq!(wall.suggested_target.as_deref(), Some("p.YearTest"));
        assert_eq!(get("Clocky.java", SmellKind::DefaultTimezone).severity, "high");
        assert_eq!(get("Clocky.java", SmellKind::StaticMutableCollection).severity, "medium");
        assert_eq!(get("Timer.java", SmellKind::Sleep).severity, "low");
        assert_eq!(get("Timer.java", SmellKind::WallClock).severity, "low");
        assert_eq!(get("Timer.java", SmellKind::Sleep).suggested_target, None);
        assert_eq!(report.counts_by_severity.get("low"), Some(&2));
        assert_eq!(report.counts_by_severity.get("high"), Some(&1));
        assert_eq!(report.counts_by_severity.get("medium"), Some(&2));
    }

    #[test]
    fn next_checks_only_name_tests_with_or_reaching_findings() {
        let report = scan_files(&[
            (
                "src/main/java/p/Registry.java",
                "package p;\npublic class Registry {\n    public static final List<String> ITEMS = new ArrayList<>();\n}\n",
            ),
            (
                "src/test/java/p/OrderTest.java",
                "package p;\npublic class OrderTest {\n    void t() { Registry.ITEMS.add(\"x\"); }\n}\n",
            ),
            (
                "src/test/java/p/LocaleTest.java",
                "package p;\npublic class LocaleTest {\n    void t() { String s = name.toLowerCase(); }\n}\n",
            ),
            (
                "src/test/java/p/CleanControlTest.java",
                "package p;\npublic class CleanControlTest {\n    void t() { new java.net.ServerSocket(0).close(); }\n}\n",
            ),
        ]);
        let checks: Vec<(&str, &str, Vec<SmellKind>)> = report
            .next_checks
            .iter()
            .map(|c| (c.target.as_str(), c.runtime.as_str(), c.kinds.clone()))
            .collect();
        assert_eq!(
            checks,
            vec![
                ("p.OrderTest", "jvm", vec![SmellKind::StaticMutableCollection]),
                ("p.LocaleTest", "jvm", vec![SmellKind::DefaultLocale]),
            ]
        );
        assert_eq!(report.next_targets, vec!["p.OrderTest".to_string(), "p.LocaleTest".to_string()]);
    }

    /// Seeded corpus from the PREEMPT campaign (`seedflake`): `seed/bad` carries one hazard per
    /// `// S<n>` marker, `seed/good` holds clean twins that must stay below medium. Tests are
    /// condensed to the lines that reach the production classes.
    const SEED_MAIN: &[(&str, &str)] = &[
        (
            "src/main/java/seed/bad/Clocky.java",
            r##"package seed.bad;
import java.text.NumberFormat;
import java.text.SimpleDateFormat;
import java.time.LocalDate;
import java.time.LocalDateTime;
import java.util.Calendar;
import java.util.Date;
public class Clocky {
    public static String greeting() {                 // S7: time-of-day
        int h = Calendar.getInstance().get(Calendar.HOUR_OF_DAY);
        return h < 12 ? "morning" : "afternoon";
    }
    public static boolean isExpired(long deadlineMs) { return System.currentTimeMillis() > deadlineMs; }
    public static int currentYear() { return LocalDate.now().getYear(); }
    public static String stamp(long epochMs) {        // S8: default timezone
        return new SimpleDateFormat("yyyy-MM-dd HH:mm").format(new Date(epochMs));
    }
    public static String price(double v) {            // S9: default locale
        return NumberFormat.getInstance().format(v);
    }
    public static String shout(String s) { return s.toUpperCase(); }
    public static String fmt(double v) { return String.format("%.2f", v); }
    public static LocalDateTime now() { return LocalDateTime.now(); }
}
"##,
        ),
        (
            "src/main/java/seed/bad/DclNoVolatile.java",
            r##"package seed.bad;
public class DclNoVolatile {
    private static DclNoVolatile instance; // S1: not volatile
    private final int[] data = new int[16];
    public static DclNoVolatile get() {
        if (instance == null) {
            synchronized (DclNoVolatile.class) {
                if (instance == null) { instance = new DclNoVolatile(); }
            }
        }
        return instance;
    }
    public int size() { return data.length; }
}
"##,
        ),
        (
            "src/main/java/seed/bad/GlobalCounter.java",
            r##"package seed.bad;
public class GlobalCounter {
    public static int value;                 // S12b: static state shared by tests
    public static int next() { return ++value; }
}
"##,
        ),
        (
            "src/main/java/seed/bad/JsonLike.java",
            r##"package seed.bad;
import java.lang.reflect.Field;
import java.util.HashMap;
import java.util.HashSet;
import java.util.Map;
import java.util.Set;
public class JsonLike {
    public static class Pojo { public int alpha = 1; public String beta = "b"; public long gamma = 3; public boolean delta = true; }
    public static String reflect(Object o) throws Exception {   // S6b: reflection order
        StringBuilder sb = new StringBuilder("{");
        for (Field f : o.getClass().getDeclaredFields()) {
            if (sb.length() > 1) sb.append(',');
            sb.append(f.getName()).append('=').append(f.get(o));
        }
        return sb.append('}').toString();
    }
    public static Map<String, Integer> counts() {                // S6a: HashMap order
        Map<String, Integer> m = new HashMap<>();
        m.put("zebra", 1); m.put("apple", 2); m.put("mango", 3); m.put("kiwi", 4); m.put("banana", 5);
        return m;
    }
    public static Set<String> tags() {
        Set<String> s = new HashSet<>();
        s.add("red"); s.add("green"); s.add("blue"); s.add("yellow"); s.add("violet");
        return s;
    }
}
"##,
        ),
        (
            "src/main/java/seed/bad/Ports.java",
            r##"package seed.bad;
import java.io.File;
import java.io.IOException;
import java.net.ServerSocket;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
public class Ports {
    public static ServerSocket listen() throws IOException { return new ServerSocket(18080); } // S10
    public static File scratch() { return new File("/tmp/seedflake-shared.txt"); }               // S11a
    public static File scratch2() { return new File(System.getProperty("java.io.tmpdir"), "seedflake-fixed-name.dat"); } // S11b
    public static void save(String s) throws IOException { Files.write(scratch().toPath(), s.getBytes(StandardCharsets.UTF_8)); }
    public static String load() throws IOException { return new String(Files.readAllBytes(scratch().toPath()), StandardCharsets.UTF_8); }
}
"##,
        ),
        (
            "src/main/java/seed/bad/Registry.java",
            r##"package seed.bad;
import java.util.ArrayList;
import java.util.List;
public class Registry {
    public static final List<String> ITEMS = new ArrayList<>(); // S12: static state shared by tests
    public static String mode = "default";
    public static void register(String s) { ITEMS.add(s); }
}
"##,
        ),
        (
            "src/main/java/seed/bad/SharedDateFormat.java",
            r##"package seed.bad;
import java.text.ParseException;
import java.text.SimpleDateFormat;
import java.util.Date;
public class SharedDateFormat {
    private static final SimpleDateFormat FMT = new SimpleDateFormat("yyyy-MM-dd"); // S5
    public static String format(Date d) { return FMT.format(d); }
    public static Date parse(String s) throws ParseException { return FMT.parse(s); }
}
"##,
        ),
        (
            "src/main/java/seed/good/AtomicMap.java",
            r##"package seed.good;
import java.util.HashMap;
import java.util.Map;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.atomic.AtomicInteger;
public class AtomicMap {
    private final ConcurrentHashMap<String, Integer> cache = new ConcurrentHashMap<>();
    private final AtomicInteger count = new AtomicInteger();
    private final Map<String, Integer> guarded = new HashMap<>();
    public Integer getOrLoad(String k) { return cache.computeIfAbsent(k, String::length); }
    public Integer putOnce(String k) { return cache.putIfAbsent(k, k.length()); }
    public void inc() { count.incrementAndGet(); }
    public void hit(String k) { cache.merge(k, 1, Integer::sum); }
    public synchronized Integer guardedGetOrLoad(String k) {   // check-then-act under a lock: fine
        if (!guarded.containsKey(k)) { guarded.put(k, k.length()); }
        return guarded.get(k);
    }
    public Integer localOnly(String k) {                        // method-local map: fine
        Map<String, Integer> m = new HashMap<>();
        if (!m.containsKey(k)) { m.put(k, 1); }
        return m.get(k);
    }
    private volatile int v;
    public synchronized void incGuardedVolatile() { v++; }     // volatile ++ under lock: fine
    public int v() { return v; }
}
"##,
        ),
        (
            "src/main/java/seed/good/Constants.java",
            r##"package seed.good;
import java.util.Arrays;
import java.util.Collections;
import java.util.List;
import java.util.logging.Logger;
public class Constants {
    private static final Logger LOG = Logger.getLogger("seed");          // not a mutable-static hazard
    public static final List<String> NAMES = Collections.unmodifiableList(Arrays.asList("a", "b"));
    public static final int MAX = 10;
    public static final String[] EMPTY = new String[0];
    public static final int DEFAULT_PORT = 8080;                          // constant, never bound in tests
    public static final String API_PATH = "/api/v1/users";               // URL path, not a filesystem path
    public static Logger log() { return LOG; }
}
"##,
        ),
        (
            "src/main/java/seed/good/DclVolatile.java",
            r##"package seed.good;
public class DclVolatile {
    private static volatile DclVolatile instance;
    public static DclVolatile get() {
        DclVolatile i = instance;
        if (i == null) {
            synchronized (DclVolatile.class) {
                i = instance;
                if (i == null) { instance = i = new DclVolatile(); }
            }
        }
        return i;
    }
}
"##,
        ),
        (
            "src/main/java/seed/good/HolderIdiom.java",
            r##"package seed.good;
public class HolderIdiom {
    private static class H { static final HolderIdiom I = new HolderIdiom(); }
    public static HolderIdiom get() { return H.I; }
    private static HolderIdiom lazy;
    public static synchronized HolderIdiom lazy() { if (lazy == null) lazy = new HolderIdiom(); return lazy; }
}
"##,
        ),
        (
            "src/main/java/seed/good/InjectedClock.java",
            r##"package seed.good;
import java.time.Clock;
import java.time.LocalTime;
public class InjectedClock {
    private final Clock clock;
    public InjectedClock(Clock clock) { this.clock = clock; }
    public String greeting() { return LocalTime.now(clock).getHour() < 12 ? "morning" : "afternoon"; }
    public long elapsedNanos(Runnable r) { long t = System.nanoTime(); r.run(); return System.nanoTime() - t; } // duration measurement: fine
}
"##,
        ),
        (
            "src/main/java/seed/good/SafeDateFormat.java",
            r##"package seed.good;
import java.text.SimpleDateFormat;
import java.time.Instant;
import java.time.ZoneOffset;
import java.time.format.DateTimeFormatter;
import java.util.Date;
import java.util.Locale;
import java.util.TimeZone;
public class SafeDateFormat {
    private static final DateTimeFormatter FMT = DateTimeFormatter.ofPattern("yyyy-MM-dd HH:mm", Locale.ROOT).withZone(ZoneOffset.UTC);
    private static final ThreadLocal<SimpleDateFormat> TL = new ThreadLocal<SimpleDateFormat>() {
        @Override protected SimpleDateFormat initialValue() {
            SimpleDateFormat f = new SimpleDateFormat("yyyy-MM-dd HH:mm", Locale.ROOT);
            f.setTimeZone(TimeZone.getTimeZone("UTC"));
            return f;
        }
    };
    public static String stamp(long epochMs) { return FMT.format(Instant.ofEpochMilli(epochMs)); }
    public static String stampLegacy(long epochMs) { return TL.get().format(new Date(epochMs)); }
    public static String shout(String s) { return s.toUpperCase(Locale.ROOT); }
    public static String fmt(double v) { return String.format(Locale.ROOT, "%.2f", v); }
}
"##,
        ),
        (
            "src/main/java/seed/good/SpinVolatile.java",
            r##"package seed.good;
public class SpinVolatile {
    private volatile boolean done;
    private int result;
    public void finish(int r) { result = r; done = true; }
    public int await() { while (!done) { Thread.yield(); } return result; }
    // single-threaded loop on a plain field that the loop body itself changes: not a spin hazard
    private int cursor;
    public int drain(int[] a) { int s = 0; while (cursor < a.length) { s += a[cursor]; cursor++; } return s; }
}
"##,
        ),
    ];

    const SEED_TESTS: &[(&str, &str)] = &[
        ("src/test/java/seed/tests/TimeZoneLocaleTest.java", "package seed.tests;\nimport seed.bad.Clocky;\npublic class TimeZoneLocaleTest {\n    @Test public void t() { Clocky.stamp(1L); Clocky.price(1.5); Clocky.greeting(); }\n}\n"),
        ("src/test/java/seed/tests/HashOrderTest.java", "package seed.tests;\nimport seed.bad.JsonLike;\npublic class HashOrderTest {\n    @Test public void t() throws Exception { JsonLike.reflect(new JsonLike.Pojo()); }\n}\n"),
        ("src/test/java/seed/tests/ResourceTest.java", "package seed.tests;\nimport seed.bad.Ports;\npublic class ResourceTest {\n    @Test public void t() throws Exception { Ports.listen().close(); Ports.save(\"x\"); }\n}\n"),
        ("src/test/java/seed/tests/RaceTest.java", "package seed.tests;\nimport seed.bad.SharedDateFormat;\npublic class RaceTest {\n    @Test public void t() { SharedDateFormat.format(null); }\n}\n"),
        ("src/test/java/seed/tests/OrderDependentTest.java", "package seed.tests;\nimport seed.bad.Registry;\npublic class OrderDependentTest {\n    @Test public void t() { Registry.register(\"x\"); }\n}\n"),
        ("src/test/java/seed/tests/OrderVictimTest.java", "package seed.tests;\nimport seed.bad.GlobalCounter;\npublic class OrderVictimTest {\n    @Test public void t() { GlobalCounter.value = 5; }\n}\n"),
        ("src/test/java/seed/tests/SleepSyncTest.java", "package seed.tests;\npublic class SleepSyncTest {\n    @Test public void t() throws Exception {\n        Thread.sleep(50);\n    }\n}\n"),
        (
            "src/test/java/seed/tests/CleanControlTest.java",
            r##"package seed.tests;
import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertNotNull;
import static org.junit.Assert.assertTrue;
import java.net.ServerSocket;
import java.nio.file.Files;
import java.nio.file.Path;
import java.time.Clock;
import java.time.Instant;
import java.time.ZoneOffset;
import java.util.LinkedHashMap;
import java.util.Map;
import java.util.TreeSet;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.TimeUnit;
import org.junit.Before;
import org.junit.Test;
import seed.bad.JsonLike;
import seed.good.AtomicMap;
import seed.good.DclVolatile;
import seed.good.InjectedClock;
import seed.good.SafeDateFormat;
public class CleanControlTest {
    private Map<String, Integer> local;
    @Before public void setUp() { local = new LinkedHashMap<>(); }
    @Test public void linkedOrder() { local.put("z", 1); local.put("a", 2); assertEquals("{z=1, a=2}", local.toString()); }
    @Test public void sortedHashContents() { assertEquals("[blue, green, red, violet, yellow]", new TreeSet<>(JsonLike.tags()).toString()); }
    @Test public void hashContentsUnordered() { assertEquals(5, JsonLike.counts().size()); assertTrue(JsonLike.tags().contains("red")); }
    @Test public void fixedZoneStamp() { assertEquals("2023-11-14 22:13", SafeDateFormat.stamp(1700000000000L)); assertEquals("2023-11-14 22:13", SafeDateFormat.stampLegacy(1700000000000L)); }
    @Test public void rootLocale() { assertEquals("TITLE", SafeDateFormat.shout("title")); assertEquals("3.14", SafeDateFormat.fmt(3.14159)); }
    @Test public void injectedClock() { assertEquals("morning", new InjectedClock(Clock.fixed(Instant.parse("2024-01-01T08:00:00Z"), ZoneOffset.UTC)).greeting()); }
    @Test public void ephemeralPort() throws Exception { try (ServerSocket s = new ServerSocket(0)) { assertTrue(s.getLocalPort() > 0); } }
    @Test public void uniqueTempFile() throws Exception { Path p = Files.createTempFile("seed", ".txt"); try { Files.write(p, new byte[]{1}); assertEquals(1, Files.size(p)); } finally { Files.delete(p); } }
    @Test public void latchSynchronized() throws Exception {
        final CountDownLatch done = new CountDownLatch(1); final int[] v = new int[1];
        Thread t = new Thread(new Runnable() { public void run() { v[0] = 42; done.countDown(); } }); t.start();
        assertTrue(done.await(10, TimeUnit.SECONDS)); assertEquals(42, v[0]); t.join();
    }
    @Test public void futureGet() throws Exception {
        ExecutorService ex = Executors.newSingleThreadExecutor();
        try { Future<Integer> f = ex.submit(() -> 21 * 2); assertEquals(42, (int) f.get(10, TimeUnit.SECONDS)); } finally { ex.shutdownNow(); }
    }
    @Test public void atomicCounters() throws Exception {
        final AtomicMap m = new AtomicMap();
        Runnable r = new Runnable() { public void run() { for (int i = 0; i < 3; i++) { m.inc(); m.hit("k"); m.incGuardedVolatile(); m.getOrLoad("key"); } } };
        Thread a = new Thread(r), b = new Thread(r); a.start(); b.start(); a.join(); b.join();
        assertEquals(6, m.v());
    }
    @Test public void volatileDcl() throws Exception {
        final Object[] got = new Object[2];
        Thread a = new Thread(new Runnable() { public void run() { got[0] = DclVolatile.get(); } });
        Thread b = new Thread(new Runnable() { public void run() { got[1] = DclVolatile.get(); } });
        a.start(); b.start(); a.join(); b.join(); assertNotNull(got[0]); assertTrue(got[0] == got[1]);
    }
}
"##,
        ),
    ];

    #[test]
    fn seeded_corpus_recall_and_clean_twins() {
        let mut files: Vec<(&str, &str)> = SEED_MAIN.to_vec();
        files.extend_from_slice(SEED_TESTS);
        let report = scan_files(&files);
        let at_least_medium = |file: &str, lines: std::ops::RangeInclusive<u32>| {
            report
                .findings
                .iter()
                .any(|f| f.file.ends_with(file) && lines.contains(&f.line) && !f.is_low())
        };
        // In scope for a line scanner. S2 (spin), S3 (check-then-act), S4 (non-atomic compound)
        // and S6a (hash iteration order) need data flow and are left to `audit-bytecode`.
        let categories: [(&str, &str, std::ops::RangeInclusive<u32>); 11] = [
            ("S1 DCL without volatile", "bad/DclNoVolatile.java", 3..=3),
            ("S5 shared SimpleDateFormat", "bad/SharedDateFormat.java", 6..=6),
            ("S6b reflection order", "bad/JsonLike.java", 9..=11),
            ("S7 wall clock", "bad/Clocky.java", 9..=14),
            ("S8 default time zone", "bad/Clocky.java", 15..=16),
            ("S9 default locale", "bad/Clocky.java", 18..=22),
            ("S10 fixed port", "bad/Ports.java", 8..=8),
            ("S11 fixed temp file", "bad/Ports.java", 9..=10),
            ("S12 static collection", "bad/Registry.java", 5..=6),
            ("S12b static counter", "bad/GlobalCounter.java", 3..=3),
            ("sleep as synchronization", "tests/SleepSyncTest.java", 4..=4),
        ];
        for (label, file, lines) in categories {
            assert!(at_least_medium(file, lines), "{label} not reported: {:#?}", report.findings);
        }
        for (label, file, line, kind) in [
            ("S11a", "bad/Ports.java", 9, SmellKind::FixedTempFile),
            ("S11b", "bad/Ports.java", 10, SmellKind::FixedTempFile),
            ("S12", "bad/Registry.java", 5, SmellKind::StaticMutableCollection),
            ("S5", "bad/SharedDateFormat.java", 6, SmellKind::SharedDateFormat),
        ] {
            assert!(
                report.findings.iter().any(|f| f.file.ends_with(file) && f.line == line && f.kind == kind),
                "{label}: expected {kind} at {file}:{line}"
            );
        }
        let good_noise: Vec<&ScanFinding> = report
            .findings
            .iter()
            .filter(|f| f.file.contains("/seed/good/") && !f.is_low())
            .collect();
        assert!(good_noise.is_empty(), "clean twins reported: {good_noise:#?}");
        assert!(
            !report.findings.iter().any(|f| f.file.ends_with("CleanControlTest.java")),
            "CleanControlTest must produce no finding"
        );
        assert!(!report.next_targets.iter().any(|t| t.ends_with("CleanControlTest")));
        assert!(report.next_targets.contains(&"seed.tests.TimeZoneLocaleTest".to_string()));
    }

    #[test]
    fn effectively_final_production_statics_are_low() {
        // Lines from logback-core 1.5.6 (SimpleRuleStore.java:36, Loader.java:34) and
        // jackson-databind 2.17.1 (DateDeserializers.java:27), which were reported >= medium.
        let report = scan_files(&[(
            "ch/qos/logback/core/Loader.java",
            "package x;\npublic class Loader {\n    static String KLEENE_STAR = \"*\";\n    private static boolean ignoreTCL = false;\n    private final static HashSet<String> _utilClasses = new HashSet<String>();\n    static {\n        ignoreTCL = Boolean.getBoolean(\"x\");\n        _utilClasses.add(\"java.util.Date\");\n    }\n    public static final List<String> ITEMS = new ArrayList<>();\n    private static int counter;\n    private static final Map<String, String> CACHE = new HashMap<>();\n    static void register(String s) { ITEMS.add(s); counter++; CACHE.put(s, s); }\n}\n",
        )]);
        let sev = |line: u32| -> String {
            report
                .findings
                .iter()
                .find(|f| f.line == line)
                .map(|f| f.severity.clone())
                .unwrap_or_else(|| panic!("no finding at {line}: {:#?}", report.findings))
        };
        assert_eq!(sev(3), "low", "constant-named, never reassigned");
        assert_eq!(sev(4), "low", "private, written only in static init");
        assert_eq!(sev(5), "low", "private table filled only in static init");
        assert_eq!(sev(10), "medium", "public collection mutated by register()");
        assert_eq!(sev(11), "high", "private counter incremented in a method");
        assert_eq!(sev(12), "medium", "private cache mutated in a method");
    }

    #[test]
    fn python_dunder_exports_and_docs_conf_are_exempt_from_mutable_static_field() {
        let report = scan_files(&[
            (
                "src/pkg/__init__.py",
                "__all__ = [\"Foo\", \"bar\"]\n__version__ = [\"1\", \"0\"]\n__author__ = {\"name\": \"Alice\"}\n",
            ),
            (
                "src/pkg/typed_exports.py",
                "__all__: list[str] = [\"Baz\"]\n__all__ += [\"Qux\"]\n__maintainer__ = [\"Bob\"]\n",
            ),
            (
                "docs/conf.py",
                "extensions = [\"sphinx.ext.autodoc\"]\nhtml_theme_options = {\"collapse\": False}\n",
            ),
            (
                "subpkg/docs/conf.py",
                "exclude_patterns = [\"_build\"]\n",
            ),
            (
                "src/pkg/state.py",
                "GLOBAL_CACHE = {}\n",
            ),
        ]);

        assert!(
            !report
                .findings
                .iter()
                .any(|f| f.file != "src/pkg/state.py" && f.kind == SmellKind::MutableStaticField),
            "expected no MutableStaticField findings for Python dunders or docs/conf.py: {:#?}",
            report.findings
        );
        assert!(
            report.findings.iter().any(|f| {
                f.file == "src/pkg/state.py"
                    && f.line == 1
                    && f.kind == SmellKind::MutableStaticField
            }),
            "expected normal Python module-level mutable global to remain flagged: {:#?}",
            report.findings
        );
    }

    #[test]
    fn python_lazy_modules_pep810_is_exempt_from_mutable_static_field() {
        let report = scan_files(&[
            (
                "src/pkg/lazy_mod.py",
                "__lazy_modules__ = [\"json\", \"re\"]\n__lazy_modules__: list[str] = [\"math\"]\n__lazy_modules__ += [\"os\"]\n",
            ),
            (
                "src/pkg/state.py",
                "CACHE = []\n",
            ),
        ]);

        assert!(
            !report
                .findings
                .iter()
                .any(|f| f.file == "src/pkg/lazy_mod.py" && f.kind == SmellKind::MutableStaticField),
            "expected PEP 810 __lazy_modules__ to be exempt from MutableStaticField: {:#?}",
            report.findings
        );
        assert!(
            report.findings.iter().any(|f| {
                f.file == "src/pkg/state.py"
                    && f.line == 1
                    && f.kind == SmellKind::MutableStaticField
            }),
            "expected normal Python module-level mutable global to remain flagged: {:#?}",
            report.findings
        );
    }
}
