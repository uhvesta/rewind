//! Static flakiness & non-determinism smell scanner for Java, Kotlin, and Python.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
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
}

impl SmellKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SmellKind::Sleep => "sleep",
            SmellKind::UnseededRandom => "unseeded_random",
            SmellKind::HardcodedPort => "hardcoded_port",
            SmellKind::AbsolutePath => "absolute_path",
            SmellKind::MutableStaticField => "mutable_static_field",
        }
    }

    pub fn base_score(self) -> u32 {
        match self {
            SmellKind::Sleep => 90,
            SmellKind::MutableStaticField => 85,
            SmellKind::UnseededRandom => 80,
            SmellKind::HardcodedPort => 75,
            SmellKind::AbsolutePath => 70,
        }
    }

    pub fn severity(self) -> &'static str {
        if self.base_score() >= 85 {
            "high"
        } else {
            "medium"
        }
    }
}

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
}

/// Ranked report returned by [`scan_directory`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanReport {
    pub root: String,
    pub files_scanned: usize,
    pub findings: Vec<ScanFinding>,
    pub counts_by_kind: BTreeMap<String, usize>,
    pub next_targets: Vec<String>,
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

fn detect_hardcoded_port(line: &str) -> Option<u16> {
    for pat in ["new ServerSocket(", "ServerSocket(", "InetSocketAddress("] {
        if let Some(idx) = line.find(pat) {
            let after = line[idx + pat.len()..].trim_start();
            // Handle either `new ServerSocket(8080)` or `new InetSocketAddress("127.0.0.1", 8080)`
            if let Some(port) = parse_leading_port(after) {
                return Some(port);
            }
            if let Some(comma) = after.find(',') {
                if let Some(port) = parse_leading_port(after[comma + 1..].trim_start()) {
                    return Some(port);
                }
            }
        }
    }

    if let Some(idx) = line.find(".bind(") {
        let after = &line[idx + ".bind(".len()..];
        if let Some(comma) = after.find(',') {
            if let Some(port) = parse_leading_port(after[comma + 1..].trim_start()) {
                return Some(port);
            }
        }
    }

    // `port = 8080`, `port: 8080`, `SERVER_PORT = 9090`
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

    // Host/URL `:port` patterns such as `localhost:8080`, `127.0.0.1:9000`, `0.0.0.0:5000`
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

fn detect_java_mutable_static(line: &str) -> bool {
    if !contains_word(line, "static") || contains_word(line, "final") {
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

fn is_python_test_file(rel_file: &str) -> bool {
    if rel_file.split('/').any(|seg| seg == "tests" || seg == "test") {
        return true;
    }
    let file_name = rel_file.rsplit('/').next().unwrap_or(rel_file);
    is_python_test_filename(file_name)
}

fn is_jvm_test_stem(stem: &str) -> bool {
    stem.ends_with("Test")
        || stem.ends_with("Tests")
        || stem.ends_with("IT")
        || stem.ends_with("Spec")
}

fn is_jvm_test_file(rel_file: &str, path: &Path) -> bool {
    if rel_file.starts_with("src/test/") || rel_file.contains("/src/test/") {
        return true;
    }
    path.file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(is_jvm_test_stem)
}

fn resolve_python_test_target(
    root: &Path,
    rel_file: &str,
    path: &Path,
    all_files: &[(String, PathBuf, Lang)],
) -> String {
    if is_python_test_file(rel_file) {
        return rel_file.to_string();
    }

    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let test_prefix_name = format!("test_{stem}.py");
    let test_suffix_name = format!("{stem}_test.py");

    let mut py_test_dir_files: Vec<&str> = all_files
        .iter()
        .filter(|(rf, _, l)| {
            *l == Lang::Python && (rf.starts_with("tests/") || rf.starts_with("test/"))
        })
        .map(|(rf, _, _)| rf.as_str())
        .collect();
    // Prefer `tests/` entries before `test/` entries, preserving deterministic order within each.
    py_test_dir_files.sort_by_key(|rf| (!rf.starts_with("tests/"), *rf));

    if !stem.is_empty() {
        if let Some(matched) = py_test_dir_files.iter().find(|rf| {
            let name = rf.rsplit('/').next().unwrap_or(rf);
            name == test_prefix_name || name == test_suffix_name
        }) {
            return (*matched).to_string();
        }
    }

    if let Some(concrete) = py_test_dir_files.iter().find(|rf| {
        let name = rf.rsplit('/').next().unwrap_or(rf);
        is_python_test_filename(name)
    }) {
        return (*concrete).to_string();
    }

    if root.join("tests").is_dir() {
        return "tests/".to_string();
    }
    if root.join("test").is_dir() {
        return "test/".to_string();
    }

    rel_file.to_string()
}

fn resolve_jvm_test_target(
    rel_file: &str,
    path: &Path,
    src: &str,
    all_files: &[(String, PathBuf, Lang)],
) -> Option<String> {
    let default_target = jvm_target_from_src(path, src)?;
    if is_jvm_test_file(rel_file, path) {
        return Some(default_target);
    }

    let module_prefix = if rel_file.starts_with("src/main/") {
        ""
    } else if let Some(idx) = rel_file.find("/src/main/") {
        &rel_file[..idx + 1]
    } else {
        ""
    };

    let test_java_prefix = format!("{module_prefix}src/test/java/");
    let test_kt_prefix = format!("{module_prefix}src/test/kotlin/");

    let test_files: Vec<(&str, &Path)> = all_files
        .iter()
        .filter(|(rf, _, l)| {
            matches!(l, Lang::Java | Lang::Kotlin)
                && (rf.starts_with(&test_java_prefix) || rf.starts_with(&test_kt_prefix))
        })
        .map(|(rf, p, _)| (rf.as_str(), p.as_path()))
        .collect();

    if test_files.is_empty() {
        return Some(default_target);
    }

    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let main_pkg = extract_java_kotlin_package(src);

    let read_target = |test_path: &Path| -> Option<(Option<String>, String)> {
        let test_src = fs::read_to_string(test_path).ok()?;
        let pkg = extract_java_kotlin_package(&test_src);
        let target = jvm_target_from_src(test_path, &test_src)?;
        Some((pkg, target))
    };

    let pick_best = |candidates: Vec<&Path>| -> Option<String> {
        let mut fallback: Option<String> = None;
        for cand_path in candidates {
            if let Some((pkg, target)) = read_target(cand_path) {
                if main_pkg.is_some() && pkg == main_pkg {
                    return Some(target);
                }
                if fallback.is_none() {
                    fallback = Some(target);
                }
            }
        }
        fallback
    };

    if !stem.is_empty() {
        for suffix in ["Test", "Tests", "IT", "Spec"] {
            let expected_stem = format!("{stem}{suffix}");
            let matching: Vec<&Path> = test_files
                .iter()
                .filter(|(_, p)| p.file_stem().and_then(|s| s.to_str()) == Some(&expected_stem))
                .map(|(_, p)| *p)
                .collect();
            if let Some(target) = pick_best(matching) {
                return Some(target);
            }
        }
    }

    let concrete_tests: Vec<&Path> = test_files
        .iter()
        .filter(|(_, p)| {
            p.file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(is_jvm_test_stem)
        })
        .map(|(_, p)| *p)
        .collect();
    if let Some(target) = pick_best(concrete_tests) {
        return Some(target);
    }

    let any_in_test: Vec<&Path> = test_files.iter().map(|(_, p)| *p).collect();
    pick_best(any_in_test).or(Some(default_target))
}

fn suggest_target_for_file(
    root: &Path,
    rel_file: &str,
    path: &Path,
    lang: Lang,
    src: &str,
    all_files: &[(String, PathBuf, Lang)],
) -> Option<String> {
    match lang {
        Lang::Python => Some(resolve_python_test_target(root, rel_file, path, all_files)),
        Lang::Java | Lang::Kotlin => resolve_jvm_test_target(rel_file, path, src, all_files),
    }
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
    findings.push(ScanFinding {
        kind,
        severity: kind.severity().to_string(),
        score: kind.base_score(),
        file: rel_file.to_string(),
        line,
        language: lang.as_str().to_string(),
        snippet: snippet.trim().to_string(),
        message: message.into(),
        suggested_target: suggested_target.clone(),
    });
}

fn scan_kotlin_mutable_statics(
    no_strings: &str,
    raw_lines: &[&str],
    rel_file: &str,
    suggested_target: &Option<String>,
    findings: &mut Vec<ScanFinding>,
) {
    let mut brace_depth = 0i32;
    let mut singleton_depths: Vec<i32> = Vec::new();
    let mut pending_singleton = false;

    for (idx, line) in no_strings.lines().enumerate() {
        let trimmed = line.trim();
        let line_no = (idx + 1) as u32;
        let raw_line = raw_lines.get(idx).copied().unwrap_or(trimmed);

        if contains_word(trimmed, "companion") && contains_word(trimmed, "object")
            || (contains_word(trimmed, "object") && !contains_word(trimmed, "fun"))
        {
            pending_singleton = true;
        }

        let in_singleton = brace_depth == 0
            || singleton_depths.last().is_some_and(|&d| brace_depth == d);

        if in_singleton && contains_word(trimmed, "var") {
            push_finding(
                findings,
                SmellKind::MutableStaticField,
                rel_file,
                line_no,
                Lang::Kotlin,
                raw_line,
                "Mutable top-level or singleton `var` leaks state across tests",
                suggested_target,
            );
        }

        for ch in line.chars() {
            if ch == '{' {
                brace_depth += 1;
                if pending_singleton {
                    singleton_depths.push(brace_depth);
                    pending_singleton = false;
                }
            } else if ch == '}' {
                if singleton_depths.last() == Some(&brace_depth) {
                    singleton_depths.pop();
                }
                brace_depth = (brace_depth - 1).max(0);
            }
        }
    }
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

    let mut findings = Vec::new();
    let files_scanned = files.len();

    for (rel_file_ref, path, lang) in &files {
        let lang = *lang;
        let rel_file = rel_file_ref.clone();
        let src = fs::read_to_string(path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let suggested_target =
            suggest_target_for_file(root, &rel_file, path, lang, &src, &files);

        let (no_comments, no_strings) = match lang {
            Lang::Java => strip_c_style_comments(&src, false),
            Lang::Kotlin => strip_c_style_comments(&src, true),
            Lang::Python => strip_python_comments(&src),
        };

        let raw_lines: Vec<&str> = src.lines().collect();
        let no_comment_lines: Vec<&str> = no_comments.lines().collect();
        let no_string_lines: Vec<&str> = no_strings.lines().collect();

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
            if let Some(port) = detect_hardcoded_port(comment_stripped_line) {
                push_finding(
                    &mut findings,
                    SmellKind::HardcodedPort,
                    &rel_file,
                    line_no,
                    lang,
                    raw_line,
                    format!("Hardcoded port {port} can collide across parallel runs (use ephemeral port 0)"),
                    &suggested_target,
                );
            }
            if let Some(prefix) = detect_absolute_path(comment_stripped_line) {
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
            match lang {
                Lang::Java if detect_java_mutable_static(code_line) => {
                    push_finding(
                        &mut findings,
                        SmellKind::MutableStaticField,
                        &rel_file,
                        line_no,
                        lang,
                        raw_line,
                        "Mutable static field leaks state between tests",
                        &suggested_target,
                    );
                }
                Lang::Python if detect_python_mutable_global(code_line) => {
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
    }

    findings.sort_by(|a, b| {
        (Reverse(a.score), &a.file, a.line, a.kind).cmp(&(Reverse(b.score), &b.file, b.line, b.kind))
    });

    let mut counts_by_kind = BTreeMap::new();
    let mut seen_targets = BTreeSet::new();
    let mut next_targets = Vec::new();
    for f in &findings {
        *counts_by_kind.entry(f.kind.as_str().to_string()).or_insert(0) += 1;
        if let Some(t) = &f.suggested_target {
            if seen_targets.insert(t.clone()) {
                next_targets.push(t.clone());
            }
        }
    }

    Ok(ScanReport {
        root: root.display().to_string(),
        files_scanned,
        findings,
        counts_by_kind,
        next_targets,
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
        assert_eq!(
            worker_finding.suggested_target.as_deref(),
            Some("tests/test_metrics.py")
        );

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
            "import time\ntime.sleep(0.1)\n",
        )
        .unwrap();

        let report = scan_directory(root).unwrap();
        assert_eq!(report.next_targets, vec!["tests/".to_string()]);
    }
}
