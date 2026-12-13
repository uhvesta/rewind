use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::capsule_v2::FlakeAxis;

/// Inclusive 1-based line range `[start, end]`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LineRange {
    pub start: u32,
    pub end: u32,
}

impl LineRange {
    /// Creates an inclusive `LineRange`, normalizing inverted bounds if `start > end`.
    pub fn new(start: u32, end: u32) -> Self {
        if start <= end {
            Self { start, end }
        } else {
            Self {
                start: end,
                end: start,
            }
        }
    }

    /// Returns `true` if `self` and `other` share at least one line.
    pub fn overlaps(&self, other: &Self) -> bool {
        self.intersection(other).is_some()
    }

    /// Returns the overlapping sub-range of `self` and `other`, if any.
    pub fn intersection(&self, other: &Self) -> Option<Self> {
        if self.start > self.end || other.start > other.end {
            return None;
        }
        let start = self.start.max(other.start);
        let end = self.end.min(other.end);
        if start <= end {
            Some(Self { start, end })
        } else {
            None
        }
    }

    /// Returns `true` if `line` falls within `[self.start, self.end]`.
    pub fn contains_line(&self, line: u32) -> bool {
        self.start <= self.end && line >= self.start && line <= self.end
    }
}

/// Diff summary for a single modified, added, deleted, or renamed file.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangedFileDiff {
    pub path: String,
    pub old_path: Option<String>,
    pub is_new_file: bool,
    pub is_deleted: bool,
    pub added_lines: Vec<LineRange>,
    pub removed_lines: Vec<LineRange>,
    pub touched_symbols: Vec<String>,
}

/// Parsed representation of a unified diff across one or more files.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffSummary {
    pub files: Vec<ChangedFileDiff>,
}

impl DiffSummary {
    /// Returns the changed file paths in diff order.
    pub fn changed_paths(&self) -> Vec<&str> {
        self.files.iter().map(|f| f.path.as_str()).collect()
    }

    /// Returns `true` if no changed files are present in the diff.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

/// Per-test coverage and dependency profile used for DeFlaker-style impact analysis.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestCoverageProfile {
    pub test_id: String,
    pub covered_files: BTreeMap<String, Vec<LineRange>>,
    pub dependent_classes: BTreeSet<String>,
    pub transitive_deps: BTreeSet<String>,
    pub known_flake_axis: Option<FlakeAxis>,
}

/// DeFlaker-style verdict category for a failing test relative to a diff.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffClassification {
    LikelyRegression,
    PreExistingFlake,
    NeedsVerification,
}

/// Detailed impact verdict explaining why a failing test was classified.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffImpactVerdict {
    pub test_id: String,
    pub classification: DiffClassification,
    pub confidence: f64,
    pub overlapping_files: Vec<String>,
    pub overlapping_lines: Vec<(String, u32, u32)>,
    pub overlapping_symbols: Vec<String>,
    pub matched_flake_axis: Option<FlakeAxis>,
    pub rationale: String,
}

#[derive(Default)]
struct FileDiffBuilder {
    path: String,
    old_path: Option<String>,
    header_old_path: Option<String>,
    header_new_path: Option<String>,
    is_new_file: bool,
    is_deleted: bool,
    added_lines: Vec<LineRange>,
    removed_lines: Vec<LineRange>,
    touched_symbols: Vec<String>,
    saw_plus_header: bool,
    saw_hunk: bool,
}

impl FileDiffBuilder {
    fn push_added_line(&mut self, line: u32) {
        if line > 0 {
            push_coalesced_line(&mut self.added_lines, line);
        }
    }

    fn push_removed_line(&mut self, line: u32) {
        if line > 0 {
            push_coalesced_line(&mut self.removed_lines, line);
        }
    }

    fn push_symbol(&mut self, symbol: String) {
        if !symbol.is_empty() && !self.touched_symbols.contains(&symbol) {
            self.touched_symbols.push(symbol);
        }
    }

    fn build(self) -> Option<ChangedFileDiff> {
        let new_p = self.header_new_path.filter(|p| !p.is_empty());
        let old_p = self.header_old_path.filter(|p| !p.is_empty());

        let path = if !self.path.is_empty() {
            self.path
        } else if let Some(ref np) = new_p {
            np.clone()
        } else if let Some(ref op) = old_p {
            op.clone()
        } else {
            return None;
        };

        let old_path = match self.old_path {
            Some(op) if op != path => Some(op),
            _ => match old_p {
                Some(op) if !self.is_new_file && !self.is_deleted && op != path => Some(op),
                _ => None,
            },
        };

        Some(ChangedFileDiff {
            path,
            old_path,
            is_new_file: self.is_new_file,
            is_deleted: self.is_deleted,
            added_lines: coalesce_ranges(self.added_lines),
            removed_lines: coalesce_ranges(self.removed_lines),
            touched_symbols: self.touched_symbols,
        })
    }
}

fn push_coalesced_line(ranges: &mut Vec<LineRange>, line: u32) {
    if let Some(last) = ranges.last_mut() {
        if last.end.saturating_add(1) == line {
            last.end = line;
            return;
        }
        if last.contains_line(line) {
            return;
        }
    }
    ranges.push(LineRange::new(line, line));
}

fn coalesce_ranges(mut ranges: Vec<LineRange>) -> Vec<LineRange> {
    if ranges.len() <= 1 {
        return ranges;
    }
    ranges.sort();
    let mut merged: Vec<LineRange> = Vec::with_capacity(ranges.len());
    for range in ranges {
        if let Some(last) = merged.last_mut() {
            if range.start <= last.end.saturating_add(1) {
                last.end = last.end.max(range.end);
                continue;
            }
        }
        merged.push(range);
    }
    merged
}

#[derive(Default)]
struct HunkState {
    active: bool,
    old_line: u32,
    old_remaining: u32,
    new_line: u32,
    new_remaining: u32,
}

impl HunkState {
    fn in_body(&self) -> bool {
        self.active && (self.old_remaining > 0 || self.new_remaining > 0)
    }
}

/// Parses standard `git diff` / unified diff output into a [`DiffSummary`].
pub fn parse_unified_diff(diff_text: &str) -> DiffSummary {
    let mut files = Vec::new();
    let mut current: Option<FileDiffBuilder> = None;
    let mut hunk = HunkState::default();

    for raw_line in diff_text.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);

        if let Some(rest) = line.strip_prefix("diff --git ") {
            if let Some(prev) = current.take().and_then(FileDiffBuilder::build) {
                files.push(prev);
            }
            hunk = HunkState::default();
            let mut builder = FileDiffBuilder::default();
            if let Some((a_path, b_path)) = parse_git_diff_header_paths(rest) {
                builder.header_old_path = Some(a_path);
                builder.header_new_path = Some(b_path.clone());
                builder.path = b_path;
            }
            current = Some(builder);
            continue;
        }

        if line.starts_with("@@ ") {
            if let Some((old_start, old_count, new_start, new_count, ctx)) = parse_hunk_header(line)
            {
                let builder = current.get_or_insert_with(FileDiffBuilder::default);
                builder.saw_hunk = true;
                if let Some(sym) = extract_symbol_from_line(ctx) {
                    builder.push_symbol(sym);
                }
                hunk = HunkState {
                    active: true,
                    old_line: old_start,
                    old_remaining: old_count,
                    new_line: new_start,
                    new_remaining: new_count,
                };
                continue;
            }
        }

        if !hunk.in_body() {
            if let Some(rest) = line.strip_prefix("--- ") {
                let start_new = match current.as_ref() {
                    None => true,
                    Some(b) => b.saw_plus_header || b.saw_hunk,
                };
                if start_new {
                    if let Some(prev) = current.take().and_then(FileDiffBuilder::build) {
                        files.push(prev);
                    }
                    hunk = HunkState::default();
                    current = Some(FileDiffBuilder::default());
                }
                if let Some(builder) = current.as_mut() {
                    let parsed = parse_diff_file_path(rest);
                    if parsed == "/dev/null" {
                        builder.is_new_file = true;
                        builder.header_old_path = None;
                    } else {
                        let norm = strip_diff_prefix(&parsed);
                        builder.header_old_path = Some(norm.clone());
                        if builder.path.is_empty() {
                            builder.path = norm;
                        }
                    }
                }
                continue;
            }

            if let Some(rest) = line.strip_prefix("+++ ") {
                if let Some(builder) = current.as_mut() {
                    builder.saw_plus_header = true;
                    let parsed = parse_diff_file_path(rest);
                    if parsed == "/dev/null" {
                        builder.is_deleted = true;
                        builder.header_new_path = None;
                        if let Some(ref old_p) = builder.header_old_path {
                            builder.path = old_p.clone();
                        }
                    } else {
                        let norm = strip_diff_prefix(&parsed);
                        builder.header_new_path = Some(norm.clone());
                        builder.path = norm;
                    }
                }
                continue;
            }
        }

        if let Some(builder) = current.as_mut() {
            if line.starts_with("@@ ") {
            if let Some((old_start, old_count, new_start, new_count, ctx)) = parse_hunk_header(line)
            {
                let builder = current.get_or_insert_with(FileDiffBuilder::default);
                builder.saw_hunk = true;
                if let Some(sym) = extract_symbol_from_line(ctx) {
                    builder.push_symbol(sym);
                }
                hunk = HunkState {
                    active: true,
                    old_line: old_start,
                    old_remaining: old_count,
                    new_line: new_start,
                    new_remaining: new_count,
                };
                continue;
            }
        }

        if !hunk.in_body() {
                if line.starts_with("new file mode ") {
                    builder.is_new_file = true;
                    continue;
                }
                if line.starts_with("deleted file mode ") {
                    builder.is_deleted = true;
                    continue;
                }
                if let Some(from) = line.strip_prefix("rename from ") {
                    let norm = normalize_path(from.trim());
                    builder.old_path = Some(norm.clone());
                    builder.header_old_path = Some(norm);
                    continue;
                }
                if let Some(to) = line.strip_prefix("rename to ") {
                    let norm = normalize_path(to.trim());
                    builder.path = norm.clone();
                    builder.header_new_path = Some(norm);
                    continue;
                }
            } else {
                if line.starts_with("\\ No newline at end of file") {
                    continue;
                }
                if let Some(content) = line.strip_prefix('+') {
                    builder.push_added_line(hunk.new_line);
                    hunk.new_line = hunk.new_line.saturating_add(1);
                    hunk.new_remaining = hunk.new_remaining.saturating_sub(1);
                    if let Some(sym) = extract_symbol_from_line(content) {
                        builder.push_symbol(sym);
                    }
                    continue;
                }
                if let Some(content) = line.strip_prefix('-') {
                    builder.push_removed_line(hunk.old_line);
                    hunk.old_line = hunk.old_line.saturating_add(1);
                    hunk.old_remaining = hunk.old_remaining.saturating_sub(1);
                    if let Some(sym) = extract_symbol_from_line(content) {
                        builder.push_symbol(sym);
                    }
                    continue;
                }
                if line.starts_with(' ') || line.is_empty() {
                    if hunk.old_remaining > 0 {
                        hunk.old_line = hunk.old_line.saturating_add(1);
                        hunk.old_remaining = hunk.old_remaining.saturating_sub(1);
                    }
                    if hunk.new_remaining > 0 {
                        hunk.new_line = hunk.new_line.saturating_add(1);
                        hunk.new_remaining = hunk.new_remaining.saturating_sub(1);
                    }
                    continue;
                }
            }
        }
    }

    if let Some(last) = current.take().and_then(FileDiffBuilder::build) {
        files.push(last);
    }

    DiffSummary { files }
}

fn parse_git_diff_header_paths(rest: &str) -> Option<(String, String)> {
    let trimmed = rest.trim();
    if trimmed.starts_with('"') {
        let (first, after_first) = take_quoted_token(trimmed)?;
        let (second, _) = take_quoted_token(after_first.trim_start())?;
        return Some((strip_diff_prefix(&first), strip_diff_prefix(&second)));
    }
    if let Some(split_idx) = trimmed.find(" b/") {
        let a_part = trimmed[..split_idx].trim();
        let b_part = trimmed[split_idx + 1..].trim();
        return Some((strip_diff_prefix(a_part), strip_diff_prefix(b_part)));
    }
    let mut parts = trimmed.split_whitespace();
    let a = parts.next()?;
    let b = parts.next()?;
    Some((strip_diff_prefix(a), strip_diff_prefix(b)))
}

fn take_quoted_token(input: &str) -> Option<(String, &str)> {
    let rest = input.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.char_indices();
    while let Some((idx, ch)) = chars.next() {
        if ch == '\\' {
            if let Some((_, esc)) = chars.next() {
                out.push(esc);
            }
        } else if ch == '"' {
            return Some((out, &rest[idx + 1..]));
        } else {
            out.push(ch);
        }
    }
    None
}

fn parse_diff_file_path(raw: &str) -> String {
    let without_ts = raw.split('\t').next().unwrap_or(raw).trim();
    if without_ts.starts_with('"') && without_ts.ends_with('"') && without_ts.len() >= 2 {
        without_ts[1..without_ts.len() - 1].to_string()
    } else {
        without_ts.to_string()
    }
}

fn strip_diff_prefix(path: &str) -> String {
    let norm = path.replace('\\', "/");
    let stripped = norm
        .strip_prefix("a/")
        .or_else(|| norm.strip_prefix("b/"))
        .unwrap_or(&norm);
    normalize_path(stripped)
}

fn normalize_path(path: &str) -> String {
    let mut s = path.replace('\\', "/");
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.to_string();
    }
    if let Some(rest) = s.strip_prefix("a/").or_else(|| s.strip_prefix("b/")) {
        s = rest.to_string();
    }
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.to_string();
    }
    s
}

fn parse_hunk_header(line: &str) -> Option<(u32, u32, u32, u32, &str)> {
    let after_open = line.strip_prefix("@@ ")?;
    let close_idx = after_open.find("@@")?;
    let range_part = after_open[..close_idx].trim();
    let context = after_open[close_idx + 2..].trim();

    let mut old_pair = None;
    let mut new_pair = None;
    for token in range_part.split_whitespace() {
        if let Some(old_spec) = token.strip_prefix('-') {
            old_pair = parse_range_spec(old_spec);
        } else if let Some(new_spec) = token.strip_prefix('+') {
            new_pair = parse_range_spec(new_spec);
        }
    }
    let (old_start, old_count) = old_pair?;
    let (new_start, new_count) = new_pair?;
    Some((old_start, old_count, new_start, new_count, context))
}

fn parse_range_spec(spec: &str) -> Option<(u32, u32)> {
    if let Some((start_s, count_s)) = spec.split_once(',') {
        let start = start_s.parse::<u32>().ok()?;
        let count = count_s.parse::<u32>().ok()?;
        Some((start, count))
    } else {
        let start = spec.parse::<u32>().ok()?;
        Some((start, 1))
    }
}

fn extract_symbol_from_line(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("//")
        || trimmed.starts_with("/*")
        || trimmed.starts_with('*')
        || trimmed.starts_with('#')
        || trimmed.starts_with("--")
    {
        return None;
    }

    if let Some(sym) = extract_keyword_symbol(trimmed, "fn ") {
        return Some(sym);
    }
    if let Some(sym) = extract_keyword_symbol(trimmed, "def ") {
        return Some(sym);
    }
    if let Some(sym) = extract_fun_symbol(trimmed) {
        return Some(sym);
    }

    for kw in [
        "class ",
        "interface ",
        "struct ",
        "enum ",
        "trait ",
        "record ",
        "object ",
    ] {
        if let Some(sym) = extract_type_keyword_symbol(trimmed, kw) {
            return Some(sym);
        }
    }

    extract_java_method_signature(trimmed)
}

fn extract_keyword_symbol(line: &str, keyword: &str) -> Option<String> {
    let idx = find_keyword_boundary(line, keyword)?;
    let prefix = line[..idx].trim();
    if !all_valid_fn_modifiers(prefix) {
        return None;
    }
    let after = line[idx + keyword.len()..].trim_start();
    take_leading_ident(after)
}

fn extract_fun_symbol(line: &str) -> Option<String> {
    let idx = find_keyword_boundary(line, "fun ")?;
    let prefix = line[..idx].trim();
    if !all_valid_fn_modifiers(prefix) {
        return None;
    }
    let mut after = line[idx + 4..].trim_start();
    if after.starts_with('<') {
        after = skip_angle_block(after)?.trim_start();
    }
    let before_paren = after.split('(').next()?.trim();
    let cleaned = strip_angle_blocks(before_paren);
    let candidate = cleaned.split('.').next_back()?.trim();
    if is_valid_ident(candidate) {
        Some(candidate.to_string())
    } else {
        None
    }
}

fn extract_type_keyword_symbol(line: &str, keyword: &str) -> Option<String> {
    let idx = find_keyword_boundary(line, keyword)?;
    let prefix = line[..idx].trim();
    if !all_valid_type_modifiers(prefix) {
        return None;
    }
    let after = line[idx + keyword.len()..].trim_start();
    take_leading_ident(after)
}

fn find_keyword_boundary(line: &str, keyword: &str) -> Option<usize> {
    let mut search_from = 0;
    while let Some(rel) = line[search_from..].find(keyword) {
        let idx = search_from + rel;
        let boundary_ok = idx == 0
            || line[..idx]
                .chars()
                .next_back()
                .map(|c| c.is_whitespace())
                .unwrap_or(false);
        if boundary_ok {
            return Some(idx);
        }
        search_from = idx + keyword.len();
    }
    None
}

fn all_valid_fn_modifiers(prefix: &str) -> bool {
    if prefix.is_empty() {
        return true;
    }
    if prefix.contains('=') || prefix.contains(';') || prefix.contains('.') {
        return false;
    }
    let cleaned = strip_parens_and_angles(prefix);
    cleaned.split_whitespace().all(|tok| {
        matches!(
            tok,
            "pub"
                | "async"
                | "unsafe"
                | "const"
                | "extern"
                | "public"
                | "private"
                | "protected"
                | "internal"
                | "override"
                | "open"
                | "final"
                | "abstract"
                | "suspend"
                | "inline"
                | "tailrec"
                | "operator"
                | "infix"
                | "static"
                | "def"
        ) || tok.starts_with('@')
            || tok.starts_with('"')
    })
}

fn all_valid_type_modifiers(prefix: &str) -> bool {
    if prefix.is_empty() {
        return true;
    }
    if prefix.contains('=') || prefix.contains(';') || prefix.contains('.') {
        return false;
    }
    let cleaned = strip_parens_and_angles(prefix);
    cleaned.split_whitespace().all(|tok| {
        matches!(
            tok,
            "pub"
                | "public"
                | "private"
                | "protected"
                | "internal"
                | "abstract"
                | "final"
                | "static"
                | "sealed"
                | "open"
                | "data"
                | "value"
                | "case"
                | "enum"
                | "annotation"
                | "inner"
                | "export"
                | "declare"
        ) || tok.starts_with('@')
    })
}

fn extract_java_method_signature(line: &str) -> Option<String> {
    let paren_idx = line.find('(')?;
    let before_paren = line[..paren_idx].trim();
    if before_paren.is_empty()
        || before_paren.contains('=')
        || before_paren.contains(';')
        || before_paren.contains("->")
    {
        return None;
    }

    let stripped = strip_angle_blocks(before_paren);
    let tokens: Vec<&str> = stripped
        .split_whitespace()
        .filter(|t| !t.starts_with('@'))
        .collect();
    if tokens.len() < 2 {
        return None;
    }

    let name = tokens.last().copied()?;
    if !is_valid_ident(name) || is_blocked_method_name(name) {
        return None;
    }
    if tokens[..tokens.len() - 1]
        .iter()
        .any(|t| is_blocked_preceding_token(t))
    {
        return None;
    }
    Some(name.to_string())
}

fn is_blocked_method_name(name: &str) -> bool {
    matches!(
        name,
        "if" | "for"
            | "while"
            | "switch"
            | "catch"
            | "return"
            | "new"
            | "throw"
            | "else"
            | "try"
            | "synchronized"
            | "assert"
            | "super"
            | "this"
            | "case"
            | "when"
    )
}

fn is_blocked_preceding_token(tok: &str) -> bool {
    matches!(
        tok,
        "return" | "new" | "throw" | "await" | "yield" | "else" | "case" | "import" | "package"
    )
}

fn take_leading_ident(s: &str) -> Option<String> {
    let ident: String = s
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    if is_valid_ident(&ident) {
        Some(ident)
    } else {
        None
    }
}

fn is_valid_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn skip_angle_block(s: &str) -> Option<&str> {
    let mut depth = 0usize;
    for (idx, ch) in s.char_indices() {
        match ch {
            '<' => depth += 1,
            '>' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(&s[idx + 1..]);
                }
            }
            _ => {}
        }
    }
    None
}

fn strip_angle_blocks(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut depth = 0usize;
    for ch in s.chars() {
        match ch {
            '<' => {
                depth += 1;
                out.push(' ');
            }
            '>' => {
                depth = depth.saturating_sub(1);
                out.push(' ');
            }
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
    }
    out
}

fn strip_parens_and_angles(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut depth = 0usize;
    for ch in s.chars() {
        match ch {
            '(' | '<' => {
                depth += 1;
                out.push(' ');
            }
            ')' | '>' => {
                depth = depth.saturating_sub(1);
                out.push(' ');
            }
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
    }
    out
}

/// Maps a changed file path to JVM class / Python module / path candidates.
pub fn map_path_to_class_candidates(path: &str) -> Vec<String> {
    let norm = normalize_path(path);
    let mut candidates = Vec::new();
    let mut push_unique = |val: String| {
        if !val.is_empty() && !candidates.contains(&val) {
            candidates.push(val);
        }
    };

    const JVM_ROOTS: &[&str] = &[
        "src/main/java/",
        "src/test/java/",
        "src/main/kotlin/",
        "src/test/kotlin/",
        "src/main/scala/",
        "src/test/scala/",
    ];

    for root in JVM_ROOTS {
        if let Some(rel) = extract_after_root(&norm, root) {
            if let Some(no_ext) = strip_jvm_ext(rel) {
                let dotted = no_ext.replace('/', ".");
                let simple = no_ext.rsplit('/').next().unwrap_or(no_ext).to_string();
                push_unique(dotted);
                push_unique(no_ext.to_string());
                push_unique(simple);
            }
        }
    }

    if let Some(no_ext) = norm.strip_suffix(".py") {
        let rel = extract_after_root(no_ext, "src/").unwrap_or(no_ext);
        let rel_clean = rel.trim_start_matches('/');
        if let Some(pkg) = rel_clean.strip_suffix("/__init__") {
            push_unique(pkg.replace('/', "."));
        }
        push_unique(rel_clean.replace('/', "."));
        if rel_clean != no_ext {
            push_unique(no_ext.trim_start_matches('/').replace('/', "."));
        }
        if let Some(stem) = no_ext.rsplit('/').next() {
            push_unique(stem.to_string());
        }
    }

    push_unique(norm.clone());
    if let Some(basename) = norm.rsplit('/').next() {
        push_unique(basename.to_string());
    }

    candidates
}

fn extract_after_root<'a>(path: &'a str, root: &str) -> Option<&'a str> {
    if let Some(rest) = path.strip_prefix(root) {
        return Some(rest);
    }
    let needle = format!("/{root}");
    if let Some(idx) = path.find(&needle) {
        return Some(&path[idx + needle.len()..]);
    }
    None
}

fn strip_jvm_ext(path: &str) -> Option<&str> {
    path.strip_suffix(".java")
        .or_else(|| path.strip_suffix(".kt"))
        .or_else(|| path.strip_suffix(".kts"))
        .or_else(|| path.strip_suffix(".scala"))
}

fn paths_match(a: &str, b: &str) -> bool {
    let na = normalize_path(a);
    let nb = normalize_path(b);
    let na = na.trim_start_matches('/');
    let nb = nb.trim_start_matches('/');
    if na.is_empty() || nb.is_empty() {
        return false;
    }
    if na == nb {
        return true;
    }
    na.ends_with(&format!("/{nb}")) || nb.ends_with(&format!("/{na}"))
}

fn contains_with_boundary(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let mut start = 0;
    while let Some(rel) = haystack[start..].find(needle) {
        let idx = start + rel;
        let end = idx + needle.len();
        let left_ok = haystack[..idx]
            .chars()
            .next_back()
            .map(|c| !is_ident_char(c))
            .unwrap_or(true);
        let right_ok = haystack[end..]
            .chars()
            .next()
            .map(|c| !is_ident_char(c))
            .unwrap_or(true);
        if left_ok && right_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

fn is_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn extract_frame_line_number(frame: &str) -> Option<u32> {
    // Check Python style: `line 42`
    let mut search = 0;
    while let Some(rel) = frame[search..].find("line ") {
        let idx = search + rel;
        let boundary_ok = idx == 0
            || frame[..idx]
                .chars()
                .next_back()
                .map(|c| !is_ident_char(c))
                .unwrap_or(true);
        if boundary_ok {
            let after = &frame[idx + 5..];
            let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
            if !digits.is_empty() {
                if let Ok(n) = digits.parse::<u32>() {
                    return Some(n);
                }
            }
        }
        search = idx + 5;
    }

    // Check `:NNN` style (e.g. `OrderService.java:42)` or `mod.py:42:`)
    let mut colon_search = 0;
    while let Some(rel) = frame[colon_search..].find(':') {
        let idx = colon_search + rel;
        let after = &frame[idx + 1..];
        let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() {
            if let Ok(n) = digits.parse::<u32>() {
                return Some(n);
            }
        }
        colon_search = idx + 1;
    }

    None
}

fn line_near_ranges(line: u32, ranges: &[LineRange], proximity: u32) -> bool {
    ranges.iter().any(|r| {
        r.start <= r.end
            && line >= r.start.saturating_sub(proximity)
            && line <= r.end.saturating_add(proximity)
    })
}

fn frame_hits_changed_file(frame: &str, file: &ChangedFileDiff, candidates: &[String]) -> bool {
    let matched_ref = candidates
        .iter()
        .any(|cand| contains_with_boundary(frame, cand));
    if !matched_ref {
        return false;
    }

    if let Some(frame_line) = extract_frame_line_number(frame) {
        if file.added_lines.is_empty() && file.removed_lines.is_empty() {
            return true;
        }
        const STACK_LINE_PROXIMITY: u32 = 5;
        return line_near_ranges(frame_line, &file.added_lines, STACK_LINE_PROXIMITY)
            || line_near_ranges(frame_line, &file.removed_lines, STACK_LINE_PROXIMITY);
    }

    true
}

fn symbol_matches_dep_class(dep: &str, symbol: &str) -> bool {
    dep == symbol
        || dep.ends_with(&format!(".{symbol}"))
        || dep.ends_with(&format!("/{symbol}"))
        || dep.ends_with(&format!("::{symbol}"))
        || dep.ends_with(&format!("${symbol}"))
}

fn candidate_in_dep_set(candidate: &str, deps: &BTreeSet<String>) -> bool {
    if deps.contains(candidate) {
        return true;
    }
    let inner_prefix = format!("{candidate}$");
    deps.iter().any(|d| d.starts_with(&inner_prefix))
}

fn path_file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Returns `true` if `path` is a build or dependency manifest. Coverage does not model the
/// build, so a change here can affect any test regardless of coverage data.
pub fn is_build_manifest_path(path: &str) -> bool {
    let norm = normalize_path(path);
    let name = path_file_name(&norm);
    let lower = name.to_ascii_lowercase();
    matches!(
        name,
        "pom.xml"
            | "build.gradle"
            | "build.gradle.kts"
            | "settings.gradle"
            | "settings.gradle.kts"
            | "gradle.properties"
            | "gradle-wrapper.properties"
            | "BUILD"
            | "BUILD.bazel"
            | "MODULE.bazel"
            | "WORKSPACE"
            | "WORKSPACE.bazel"
            | "Cargo.toml"
            | "Cargo.lock"
            | "pyproject.toml"
            | "uv.lock"
            | "poetry.lock"
            | "Pipfile"
            | "Pipfile.lock"
            | "setup.py"
            | "setup.cfg"
            | "package.json"
            | "package-lock.json"
            | "npm-shrinkwrap.json"
            | "yarn.lock"
            | "pnpm-lock.yaml"
    ) || name.ends_with(".bzl")
        || name.ends_with(".versions.toml")
        || (lower.starts_with("requirements") && lower.ends_with(".txt"))
}

/// Returns `true` if `path` is documentation, licence, or repo metadata that cannot affect
/// test execution. Anything under a source/test/resource directory is never inert (a `.txt`
/// or `.md` there may be a test input), nor are CI workflows or build manifests.
pub fn is_inert_path(path: &str) -> bool {
    let norm = normalize_path(path);
    if norm.is_empty() || is_build_manifest_path(&norm) {
        return false;
    }
    let components: Vec<&str> = norm.split('/').collect();
    let (dirs, name) = components.split_at(components.len() - 1);
    let name = name[0];
    if dirs.iter().any(|d| {
        matches!(
            *d,
            "src" | "test" | "tests" | "testdata" | "test-data" | "resources" | "fixtures"
        )
    }) {
        return false;
    }
    if norm.starts_with(".github/workflows/") {
        return false;
    }
    if matches!(dirs.first(), Some(&"docs") | Some(&"doc")) {
        return true;
    }
    let upper = name.to_ascii_uppercase();
    if [
        "LICENSE",
        "NOTICE",
        "CHANGELOG",
        "CONTRIBUTING",
        "AUTHORS",
        "CODEOWNERS",
        ".GITIGNORE",
        ".GITATTRIBUTES",
        ".EDITORCONFIG",
    ]
    .iter()
    .any(|p| upper.starts_with(p))
    {
        return true;
    }
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => matches!(
            ext.to_ascii_lowercase().as_str(),
            "md" | "markdown"
                | "txt"
                | "adoc"
                | "rst"
                | "png"
                | "jpg"
                | "jpeg"
                | "gif"
                | "svg"
                | "ico"
        ),
        _ => false,
    }
}

/// Returns `true` if the diff is non-empty and every changed path (including rename sources)
/// is inert per [`is_inert_path`].
fn diff_is_inert(diff: &DiffSummary) -> bool {
    !diff.files.is_empty()
        && diff.files.iter().all(|f| {
            is_inert_path(&f.path) && f.old_path.as_deref().map(is_inert_path).unwrap_or(true)
        })
}

/// Classifies a single test failure using DeFlaker-style diff, coverage, stack, and flake-axis signals.
pub fn classify_failure(
    diff: &DiffSummary,
    coverage: &TestCoverageProfile,
    failure_stack_frames: &[String],
    observed_flake_axis: Option<FlakeAxis>,
) -> DiffImpactVerdict {
    let mut overlapping_files: Vec<String> = Vec::new();
    let mut overlapping_lines: Vec<(String, u32, u32)> = Vec::new();
    let mut overlapping_symbols: Vec<String> = Vec::new();
    let mut direct_stack_hit = false;
    let mut dep_overlap = false;

    let mut push_file = |path: &str| {
        if !overlapping_files.iter().any(|p| p == path) {
            overlapping_files.push(path.to_string());
        }
    };

    for file in &diff.files {
        let mut file_hit = false;

        // 1. Exact line overlap against covered_files.
        for (cov_path, cov_ranges) in &coverage.covered_files {
            let matches_path = paths_match(&file.path, cov_path)
                || file
                    .old_path
                    .as_deref()
                    .map(|op| paths_match(op, cov_path))
                    .unwrap_or(false);
            if !matches_path {
                continue;
            }
            for diff_range in file.added_lines.iter().chain(file.removed_lines.iter()) {
                for cov_range in cov_ranges {
                    if let Some(inter) = diff_range.intersection(cov_range) {
                        let tuple = (file.path.clone(), inter.start, inter.end);
                        if !overlapping_lines.contains(&tuple) {
                            overlapping_lines.push(tuple);
                        }
                        file_hit = true;
                    }
                }
            }
        }

        // Build class/module candidates for stack and dependency checks.
        let mut candidates = map_path_to_class_candidates(&file.path);
        if let Some(ref old_p) = file.old_path {
            for cand in map_path_to_class_candidates(old_p) {
                if !candidates.contains(&cand) {
                    candidates.push(cand);
                }
            }
        }

        // 2. Direct stack frame hit.
        if failure_stack_frames
            .iter()
            .any(|frame| frame_hits_changed_file(frame, file, &candidates))
        {
            direct_stack_hit = true;
            file_hit = true;
        }

        // 3. Touched symbol overlap with stack frames or dependent_classes.
        for sym in &file.touched_symbols {
            let in_stack = failure_stack_frames
                .iter()
                .any(|frame| contains_with_boundary(frame, sym));
            let in_deps = coverage
                .dependent_classes
                .iter()
                .any(|dep| symbol_matches_dep_class(dep, sym));
            if in_stack || in_deps {
                if !overlapping_symbols.contains(sym) {
                    overlapping_symbols.push(sym.clone());
                }
                file_hit = true;
            }
        }

        // 4. Transitive/direct class dependency overlap.
        let hits_dep = candidates.iter().any(|cand| {
            candidate_in_dep_set(cand, &coverage.dependent_classes)
                || candidate_in_dep_set(cand, &coverage.transitive_deps)
        });
        if hits_dep {
            dep_overlap = true;
            file_hit = true;
        }

        if file_hit {
            push_file(&file.path);
        }
    }

    let effective_flake_axis = observed_flake_axis.or(coverage.known_flake_axis);
    let has_line_overlap = !overlapping_lines.is_empty();
    let has_symbol_overlap = !overlapping_symbols.is_empty();
    let has_direct_overlap = has_line_overlap || direct_stack_hit || has_symbol_overlap;
    let has_coverage_data = !coverage.covered_files.is_empty()
        || !coverage.dependent_classes.is_empty()
        || !coverage.transitive_deps.is_empty();
    let mut changed_manifests: Vec<&str> = Vec::new();
    for f in &diff.files {
        for p in std::iter::once(f.path.as_str()).chain(f.old_path.as_deref()) {
            if is_build_manifest_path(p) && !changed_manifests.contains(&p) {
                changed_manifests.push(p);
            }
        }
    }

    let (classification, confidence, rationale) = if has_direct_overlap {
        let conf = if has_line_overlap && direct_stack_hit {
            0.95
        } else if has_line_overlap || direct_stack_hit {
            0.90
        } else {
            0.85
        };
        let reason = format!(
            "direct diff overlap (lines: {}, stack_hit: {}, symbols: {}) in [{}]",
            overlapping_lines.len(),
            direct_stack_hit,
            overlapping_symbols.len(),
            overlapping_files.join(", ")
        );
        (DiffClassification::LikelyRegression, conf, reason)
    } else if dep_overlap {
        if let Some(axis) = effective_flake_axis {
            (
                DiffClassification::NeedsVerification,
                0.55,
                format!(
                    "dependency-only overlap in [{}] with flake axis {:?}; run counterfactual repro",
                    overlapping_files.join(", "),
                    axis
                ),
            )
        } else {
            (
                DiffClassification::LikelyRegression,
                0.72,
                format!(
                    "changed class/module in test dependency graph [{}] with no flake axis",
                    overlapping_files.join(", ")
                ),
            )
        }
    } else if !changed_manifests.is_empty() {
        (
            DiffClassification::NeedsVerification,
            0.55,
            format!(
                "build/dependency manifest changed ({}): can affect any test; verify on base commit",
                changed_manifests.join(", ")
            ),
        )
    } else if diff_is_inert(diff) {
        (
            DiffClassification::PreExistingFlake,
            0.95,
            format!(
                "diff changes only documentation/metadata files ({}): cannot affect test execution",
                diff.changed_paths().join(", ")
            ),
        )
    } else if let (Some(axis), false) = (effective_flake_axis, has_coverage_data) {
        (
            DiffClassification::NeedsVerification,
            0.50,
            format!(
                "flake axis {:?} shows the failure is nondeterministic, but without coverage or \
                 dependency data it does not show the diff did not introduce it; supply --coverage \
                 or reproduce the failing seed on the base commit",
                axis
            ),
        )
    } else if let Some(axis) = effective_flake_axis {
        let conf = if observed_flake_axis.is_some() {
            0.92
        } else {
            0.85
        };
        let source = if observed_flake_axis.is_some() {
            "observed"
        } else {
            "known"
        };
        (
            DiffClassification::PreExistingFlake,
            conf,
            format!(
                "test untouched by diff and matches {} flake axis {:?}",
                source, axis
            ),
        )
    } else if has_coverage_data {
        (
            DiffClassification::NeedsVerification,
            0.60,
            "untouched by diff per coverage graph, but no confirmed flake axis yet".to_string(),
        )
    } else {
        (
            DiffClassification::NeedsVerification,
            0.30,
            "missing coverage and dependency data; cannot rule out diff impact".to_string(),
        )
    };

    DiffImpactVerdict {
        test_id: coverage.test_id.clone(),
        classification,
        confidence,
        overlapping_files,
        overlapping_lines,
        overlapping_symbols,
        matched_flake_axis: effective_flake_axis,
        rationale,
    }
}

/// Classifies a batch of test failures against a parsed diff, preserving input order.
pub fn classify_failures_batch(
    diff: &DiffSummary,
    failures: &[(TestCoverageProfile, Vec<String>, Option<FlakeAxis>)],
) -> Vec<DiffImpactVerdict> {
    failures
        .iter()
        .map(|(coverage, frames, axis)| classify_failure(diff, coverage, frames, *axis))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_range_operations() {
        let a = LineRange::new(10, 20);
        let b = LineRange::new(15, 25);
        let c = LineRange::new(21, 30);
        let inverted = LineRange::new(20, 10);

        assert_eq!(inverted, a);
        assert!(a.overlaps(&b));
        assert!(!a.overlaps(&c));
        assert_eq!(a.intersection(&b), Some(LineRange::new(15, 20)));
        assert_eq!(a.intersection(&c), None);
        assert!(a.contains_line(10));
        assert!(a.contains_line(20));
        assert!(!a.contains_line(21));
    }

    #[test]
    fn parse_unified_diff_multifile_java_python_new_deleted_multihunk() {
        let diff = "\
diff --git a/src/main/java/com/acme/OrderService.java b/src/main/java/com/acme/OrderService.java
index 1111111..2222222 100644
--- a/src/main/java/com/acme/OrderService.java
+++ b/src/main/java/com/acme/OrderService.java
@@ -10,4 +10,6 @@ public class OrderService {
     public void existing() {
+        int a = 1;
+        int b = 2;
     }
@@ -40,2 +42,4 @@ public void processOrder(Order o) {
-        oldCall();
+        public boolean validateOrder(Order o) {
+            return o != null;
+        }
diff --git a/src/pkg/new_helper.py b/src/pkg/new_helper.py
new file mode 100644
index 0000000..3333333
--- /dev/null
+++ b/src/pkg/new_helper.py
@@ -0,0 +1,4 @@
+class NewHelper:
+    async def fetch_data(self):
+        return 42
+
diff --git a/src/main/java/com/acme/LegacyCache.java b/src/main/java/com/acme/LegacyCache.java
deleted file mode 100644
index 4444444..0000000
--- a/src/main/java/com/acme/LegacyCache.java
+++ /dev/null
@@ -1,3 +0,0 @@
-public class LegacyCache {
-    public void clearCache() {}
-}
";

        let summary = parse_unified_diff(diff);
        assert!(!summary.is_empty());
        assert_eq!(
            summary.changed_paths(),
            vec![
                "src/main/java/com/acme/OrderService.java",
                "src/pkg/new_helper.py",
                "src/main/java/com/acme/LegacyCache.java",
            ]
        );

        let java_file = &summary.files[0];
        assert!(!java_file.is_new_file);
        assert!(!java_file.is_deleted);
        assert_eq!(
            java_file.added_lines,
            vec![LineRange::new(11, 12), LineRange::new(42, 44)]
        );
        assert_eq!(java_file.removed_lines, vec![LineRange::new(40, 40)]);
        assert_eq!(
            java_file.touched_symbols,
            vec!["OrderService", "processOrder", "validateOrder"]
        );

        let py_file = &summary.files[1];
        assert!(py_file.is_new_file);
        assert!(!py_file.is_deleted);
        assert_eq!(py_file.added_lines, vec![LineRange::new(1, 4)]);
        assert!(py_file.removed_lines.is_empty());
        assert_eq!(py_file.touched_symbols, vec!["NewHelper", "fetch_data"]);

        let del_file = &summary.files[2];
        assert!(!del_file.is_new_file);
        assert!(del_file.is_deleted);
        assert!(del_file.added_lines.is_empty());
        assert_eq!(del_file.removed_lines, vec![LineRange::new(1, 3)]);
        assert_eq!(del_file.touched_symbols, vec!["LegacyCache", "clearCache"]);
    }

    #[test]
    fn parse_unified_diff_extracts_rust_and_kotlin_symbols_and_ignores_calls() {
        let diff = "\
diff --git a/crates/core/src/lib.rs b/crates/core/src/lib.rs
--- a/crates/core/src/lib.rs
+++ b/crates/core/src/lib.rs
@@ -5,2 +5,4 @@ pub struct Config {
+pub fn load_config() {
+    let x = helper_call();
+}
diff --git a/src/main/kotlin/com/acme/Repo.kt b/src/main/kotlin/com/acme/Repo.kt
--- a/src/main/kotlin/com/acme/Repo.kt
+++ b/src/main/kotlin/com/acme/Repo.kt
@@ -1,2 +1,3 @@
+override suspend fun saveItem(id: String) {
+    return persist(id)
+}
";
        let summary = parse_unified_diff(diff);
        assert_eq!(
            summary.files[0].touched_symbols,
            vec!["Config", "load_config"]
        );
        assert_eq!(summary.files[1].touched_symbols, vec!["saveItem"]);
    }

    #[test]
    fn map_path_to_class_candidates_all_languages() {
        let java = map_path_to_class_candidates("./a/src/main/java/com/acme/OrderService.java");
        assert!(java.contains(&"com.acme.OrderService".to_string()));
        assert!(java.contains(&"com/acme/OrderService".to_string()));
        assert!(java.contains(&"OrderService".to_string()));
        assert!(java.contains(&"OrderService.java".to_string()));
        assert!(java.contains(&"src/main/java/com/acme/OrderService.java".to_string()));

        let kt = map_path_to_class_candidates("services/orders/src/test/kotlin/com/acme/RepoTest.kt");
        assert!(kt.contains(&"com.acme.RepoTest".to_string()));
        assert!(kt.contains(&"com/acme/RepoTest".to_string()));
        assert!(kt.contains(&"RepoTest".to_string()));

        let scala = map_path_to_class_candidates("src/main/scala/io/rewind/Engine.scala");
        assert!(scala.contains(&"io.rewind.Engine".to_string()));
        assert!(scala.contains(&"io/rewind/Engine".to_string()));
        assert!(scala.contains(&"Engine".to_string()));

        let py_src = map_path_to_class_candidates("src/pkg/mod.py");
        assert!(py_src.contains(&"pkg.mod".to_string()));
        assert!(py_src.contains(&"mod".to_string()));
        assert!(py_src.contains(&"mod.py".to_string()));
        assert!(py_src.contains(&"src/pkg/mod.py".to_string()));

        let py_flat = map_path_to_class_candidates("pkg/sub/worker.py");
        assert!(py_flat.contains(&"pkg.sub.worker".to_string()));
        assert!(py_flat.contains(&"worker".to_string()));
    }

    fn sample_diff() -> DiffSummary {
        DiffSummary {
            files: vec![ChangedFileDiff {
                path: "src/main/java/com/acme/OrderService.java".to_string(),
                old_path: None,
                is_new_file: false,
                is_deleted: false,
                added_lines: vec![LineRange::new(40, 48)],
                removed_lines: vec![LineRange::new(39, 39)],
                touched_symbols: vec!["processOrder".to_string()],
            }],
        }
    }

    #[test]
    fn classify_direct_line_overlap_is_likely_regression() {
        let diff = sample_diff();
        let mut covered = BTreeMap::new();
        covered.insert(
            "./src/main/java/com/acme/OrderService.java".to_string(),
            vec![LineRange::new(35, 45)],
        );
        let cov = TestCoverageProfile {
            test_id: "OrderTest#testCreate".to_string(),
            covered_files: covered,
            ..Default::default()
        };

        let verdict = classify_failure(&diff, &cov, &[], None);
        assert_eq!(verdict.classification, DiffClassification::LikelyRegression);
        assert!((verdict.confidence - 0.90).abs() < f64::EPSILON);
        assert_eq!(
            verdict.overlapping_lines,
            vec![
                ("src/main/java/com/acme/OrderService.java".to_string(), 40, 45),
                ("src/main/java/com/acme/OrderService.java".to_string(), 39, 39),
            ]
        );
        assert_eq!(
            verdict.overlapping_files,
            vec!["src/main/java/com/acme/OrderService.java".to_string()]
        );
    }

    #[test]
    fn classify_direct_stack_hit_and_line_overlap_boosts_confidence() {
        let diff = sample_diff();
        let mut covered = BTreeMap::new();
        covered.insert(
            "src/main/java/com/acme/OrderService.java".to_string(),
            vec![LineRange::new(42, 50)],
        );
        let cov = TestCoverageProfile {
            test_id: "OrderTest#testStack".to_string(),
            covered_files: covered,
            ..Default::default()
        };
        let frames = vec!["at com.acme.OrderService.processOrder(OrderService.java:43)".to_string()];

        let verdict = classify_failure(&diff, &cov, &frames, None);
        assert_eq!(verdict.classification, DiffClassification::LikelyRegression);
        assert!((verdict.confidence - 0.95).abs() < f64::EPSILON);
        assert_eq!(verdict.overlapping_symbols, vec!["processOrder".to_string()]);
    }

    #[test]
    fn classify_direct_stack_hit_only_is_likely_regression() {
        let diff = sample_diff();
        let cov = TestCoverageProfile {
            test_id: "OrderTest#testStackOnly".to_string(),
            ..Default::default()
        };
        let frames = vec!["at com.acme.OrderService.other(OrderService.java:44)".to_string()];

        let verdict = classify_failure(&diff, &cov, &frames, None);
        assert_eq!(verdict.classification, DiffClassification::LikelyRegression);
        assert!((verdict.confidence - 0.90).abs() < f64::EPSILON);
    }

    #[test]
    fn classify_transitive_dep_without_flake_axis_is_likely_regression() {
        let diff = sample_diff();
        let mut transitive_deps = BTreeSet::new();
        transitive_deps.insert("com.acme.OrderService".to_string());
        let cov = TestCoverageProfile {
            test_id: "CheckoutTest#testFlow".to_string(),
            transitive_deps,
            ..Default::default()
        };

        let verdict = classify_failure(&diff, &cov, &[], None);
        assert_eq!(verdict.classification, DiffClassification::LikelyRegression);
        assert!((verdict.confidence - 0.72).abs() < f64::EPSILON);
    }

    #[test]
    fn classify_transitive_dep_with_flake_axis_needs_verification() {
        let diff = sample_diff();
        let mut dependent_classes = BTreeSet::new();
        dependent_classes.insert("com.acme.OrderService".to_string());
        let cov = TestCoverageProfile {
            test_id: "CheckoutTest#testAsync".to_string(),
            dependent_classes,
            ..Default::default()
        };

        let verdict = classify_failure(
            &diff,
            &cov,
            &[],
            Some(FlakeAxis::ThreadOrAsyncScheduleRace),
        );
        assert_eq!(verdict.classification, DiffClassification::NeedsVerification);
        assert!((verdict.confidence - 0.55).abs() < f64::EPSILON);
        assert_eq!(
            verdict.matched_flake_axis,
            Some(FlakeAxis::ThreadOrAsyncScheduleRace)
        );
    }

    #[test]
    fn classify_untouched_with_observed_flake_axis_is_pre_existing_flake() {
        let diff = sample_diff();
        let mut covered = BTreeMap::new();
        covered.insert(
            "src/main/java/com/acme/Unrelated.java".to_string(),
            vec![LineRange::new(1, 20)],
        );
        let cov = TestCoverageProfile {
            test_id: "TimingTest#testDeadline".to_string(),
            covered_files: covered,
            known_flake_axis: Some(FlakeAxis::TestOrderPollution),
            ..Default::default()
        };

        let verdict = classify_failure(&diff, &cov, &[], Some(FlakeAxis::TimeOrDeadlineMargin));
        assert_eq!(verdict.classification, DiffClassification::PreExistingFlake);
        assert!((verdict.confidence - 0.92).abs() < f64::EPSILON);
        assert_eq!(
            verdict.matched_flake_axis,
            Some(FlakeAxis::TimeOrDeadlineMargin)
        );
        assert!(verdict.overlapping_files.is_empty());
    }

    #[test]
    fn classify_untouched_with_known_flake_axis_is_pre_existing_flake() {
        let diff = sample_diff();
        let mut covered = BTreeMap::new();
        covered.insert(
            "src/main/java/com/acme/Unrelated.java".to_string(),
            vec![LineRange::new(1, 20)],
        );
        let cov = TestCoverageProfile {
            test_id: "PollutingTest#testState".to_string(),
            covered_files: covered,
            known_flake_axis: Some(FlakeAxis::TestOrderPollution),
            ..Default::default()
        };

        let verdict = classify_failure(&diff, &cov, &[], None);
        assert_eq!(verdict.classification, DiffClassification::PreExistingFlake);
        assert!((verdict.confidence - 0.85).abs() < f64::EPSILON);
        assert_eq!(
            verdict.matched_flake_axis,
            Some(FlakeAxis::TestOrderPollution)
        );
    }

    #[test]
    fn classify_untouched_without_flake_axis_with_coverage_needs_verification() {
        let diff = sample_diff();
        let mut covered = BTreeMap::new();
        covered.insert(
            "src/main/java/com/acme/Unrelated.java".to_string(),
            vec![LineRange::new(1, 20)],
        );
        let cov = TestCoverageProfile {
            test_id: "OtherTest#testOther".to_string(),
            covered_files: covered,
            ..Default::default()
        };

        let verdict = classify_failure(&diff, &cov, &[], None);
        assert_eq!(verdict.classification, DiffClassification::NeedsVerification);
        assert!((verdict.confidence - 0.60).abs() < f64::EPSILON);
    }

    #[test]
    fn classify_empty_coverage_needs_verification_low_confidence() {
        let diff = sample_diff();
        let cov = TestCoverageProfile {
            test_id: "UncoveredTest#testUnknown".to_string(),
            ..Default::default()
        };

        let verdict = classify_failure(&diff, &cov, &[], None);
        assert_eq!(verdict.classification, DiffClassification::NeedsVerification);
        assert!((verdict.confidence - 0.30).abs() < f64::EPSILON);
    }

    #[test]
    fn classify_failures_batch_preserves_order_and_classifies_each() {
        let diff = sample_diff();
        let mut cov_direct = TestCoverageProfile {
            test_id: "T1".to_string(),
            ..Default::default()
        };
        cov_direct.covered_files.insert(
            "src/main/java/com/acme/OrderService.java".to_string(),
            vec![LineRange::new(40, 42)],
        );

        let mut cov_untouched = TestCoverageProfile {
            test_id: "T2".to_string(),
            known_flake_axis: Some(FlakeAxis::UnseededRandomness),
            ..Default::default()
        };
        cov_untouched.covered_files.insert(
            "src/main/java/com/acme/Other.java".to_string(),
            vec![LineRange::new(1, 5)],
        );

        let cov_empty = TestCoverageProfile {
            test_id: "T3".to_string(),
            ..Default::default()
        };

        let batch = vec![
            (cov_direct, vec![], None),
            (cov_untouched, vec![], None),
            (cov_empty, vec![], None),
        ];

        let verdicts = classify_failures_batch(&diff, &batch);
        assert_eq!(verdicts.len(), 3);
        assert_eq!(verdicts[0].test_id, "T1");
        assert_eq!(verdicts[0].classification, DiffClassification::LikelyRegression);
        assert_eq!(verdicts[1].test_id, "T2");
        assert_eq!(verdicts[1].classification, DiffClassification::PreExistingFlake);
        assert_eq!(verdicts[2].test_id, "T3");
        assert_eq!(verdicts[2].classification, DiffClassification::NeedsVerification);
    }

    fn diff_of_paths(paths: &[&str]) -> DiffSummary {
        DiffSummary {
            files: paths
                .iter()
                .map(|p| ChangedFileDiff {
                    path: p.to_string(),
                    old_path: None,
                    is_new_file: false,
                    is_deleted: false,
                    added_lines: vec![LineRange::new(40, 44)],
                    removed_lines: vec![],
                    touched_symbols: vec![],
                })
                .collect(),
        }
    }

    fn unrelated_coverage(test_id: &str) -> TestCoverageProfile {
        let mut cov = TestCoverageProfile {
            test_id: test_id.to_string(),
            ..Default::default()
        };
        cov.covered_files.insert(
            "src/main/java/com/acme/Unrelated.java".to_string(),
            vec![LineRange::new(1, 20)],
        );
        cov
    }

    #[test]
    fn classify_flake_axis_without_coverage_needs_verification() {
        // Regression for F-PREEMPT-09: a flake axis alone is no evidence the test does not
        // execute the changed code.
        let diff = diff_of_paths(&["src/main/java/com/acme/Clock.java"]);
        let cov = TestCoverageProfile {
            test_id: "com.acme.OrderTest#testPay".to_string(),
            ..Default::default()
        };
        let frames = vec!["com.acme.OrderService.pay(OrderService.java:42)".to_string()];
        let verdict =
            classify_failure(&diff, &cov, &frames, Some(FlakeAxis::ThreadOrAsyncScheduleRace));
        assert_eq!(verdict.classification, DiffClassification::NeedsVerification);
        assert!((verdict.confidence - 0.50).abs() < f64::EPSILON);
        assert!(verdict.rationale.contains("--coverage"));
        assert!(verdict.rationale.contains("base commit"));

        // Known (profile) axis without coverage data behaves the same.
        let cov_known = TestCoverageProfile {
            test_id: "com.acme.OrderTest#testPay".to_string(),
            known_flake_axis: Some(FlakeAxis::TestOrderPollution),
            ..Default::default()
        };
        let verdict = classify_failure(&diff, &cov_known, &[], None);
        assert_eq!(verdict.classification, DiffClassification::NeedsVerification);
        assert!((verdict.confidence - 0.50).abs() < f64::EPSILON);
    }

    #[test]
    fn classify_flake_axis_with_coverage_no_overlap_is_pre_existing_flake() {
        let diff = diff_of_paths(&["src/main/java/com/acme/Clock.java"]);
        let cov = unrelated_coverage("com.acme.OrderTest#testPay");
        let verdict =
            classify_failure(&diff, &cov, &[], Some(FlakeAxis::ThreadOrAsyncScheduleRace));
        assert_eq!(verdict.classification, DiffClassification::PreExistingFlake);
        assert!((verdict.confidence - 0.92).abs() < f64::EPSILON);
    }

    #[test]
    fn classify_readme_only_diff_is_pre_existing_flake_with_and_without_axis() {
        let diff = diff_of_paths(&["README.md", "docs/guide/setup.adoc", "LICENSE"]);
        let cov = TestCoverageProfile {
            test_id: "com.acme.OrderTest#testPay".to_string(),
            ..Default::default()
        };
        let frames = vec!["com.acme.OrderTest.testPay(OrderTest.java:12)".to_string()];
        for axis in [None, Some(FlakeAxis::ThreadOrAsyncScheduleRace)] {
            let verdict = classify_failure(&diff, &cov, &frames, axis);
            assert_eq!(verdict.classification, DiffClassification::PreExistingFlake);
            assert!((verdict.confidence - 0.95).abs() < f64::EPSILON);
            assert!(verdict.rationale.contains("README.md"));
            assert!(verdict.rationale.contains("cannot affect test execution"));
        }
    }

    #[test]
    fn inert_path_rules() {
        for p in [
            "README.md",
            "CHANGELOG",
            "LICENSE-APACHE",
            "NOTICE.txt",
            ".gitignore",
            ".github/CODEOWNERS",
            ".github/ISSUE_TEMPLATE/bug.md",
            "docs/index.html",
            "doc/arch.png",
            "a/README.rst",
        ] {
            assert!(is_inert_path(p), "{p} should be inert");
        }
        for p in [
            "src/test/resources/orders.json",
            "src/test/resources/expected.txt",
            "src/main/resources/messages.md",
            "module/src/main/resources/banner.txt",
            "tests/data/golden.txt",
            ".github/workflows/ci.yml",
            "requirements-dev.txt",
            "pom.xml",
            "gradle/libs.versions.toml",
            "src/main/java/com/acme/Clock.java",
            "Makefile",
            "",
        ] {
            assert!(!is_inert_path(p), "{p} should not be inert");
        }
        // Empty diff is not inert (keeps the missing-data behaviour).
        assert!(!diff_is_inert(&DiffSummary::default()));
        // Rename from code into docs is not inert.
        let mut renamed = diff_of_paths(&["docs/Old.md"]);
        renamed.files[0].old_path = Some("src/main/java/com/acme/Old.java".to_string());
        assert!(!diff_is_inert(&renamed));
    }

    #[test]
    fn classify_test_resource_diff_is_not_inert() {
        let diff = diff_of_paths(&["src/test/resources/orders.json"]);
        let cov = TestCoverageProfile {
            test_id: "com.acme.OrderTest#testPay".to_string(),
            ..Default::default()
        };
        let verdict = classify_failure(&diff, &cov, &[], None);
        assert_eq!(verdict.classification, DiffClassification::NeedsVerification);
        assert!((verdict.confidence - 0.30).abs() < f64::EPSILON);
    }

    #[test]
    fn classify_build_manifest_only_diff_needs_verification_even_with_coverage() {
        let diff = diff_of_paths(&["pom.xml"]);
        let cov = unrelated_coverage("com.acme.OrderTest#testPay");
        let verdict =
            classify_failure(&diff, &cov, &[], Some(FlakeAxis::ThreadOrAsyncScheduleRace));
        assert_eq!(verdict.classification, DiffClassification::NeedsVerification);
        assert!((verdict.confidence - 0.55).abs() < f64::EPSILON);
        assert!(verdict.rationale.contains("build/dependency manifest changed (pom.xml)"));
        // Manifest plus docs is still a manifest change, never inert.
        let diff = diff_of_paths(&["README.md", "gradle/libs.versions.toml"]);
        let verdict = classify_failure(&diff, &cov, &[], None);
        assert_eq!(verdict.classification, DiffClassification::NeedsVerification);
        assert!((verdict.confidence - 0.55).abs() < f64::EPSILON);
    }

    #[test]
    fn classify_mixed_readme_and_code_with_stack_hit_is_likely_regression() {
        let diff = diff_of_paths(&["README.md", "src/main/java/com/acme/OrderService.java"]);
        let cov = TestCoverageProfile {
            test_id: "com.acme.OrderTest#testPay".to_string(),
            ..Default::default()
        };
        let frames = vec!["com.acme.OrderService.pay(OrderService.java:42)".to_string()];
        let verdict =
            classify_failure(&diff, &cov, &frames, Some(FlakeAxis::ThreadOrAsyncScheduleRace));
        assert_eq!(verdict.classification, DiffClassification::LikelyRegression);
        assert!((verdict.confidence - 0.90).abs() < f64::EPSILON);
    }
}
