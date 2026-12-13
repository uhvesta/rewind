//! Shared Gradle failure analysis used by `rewind diagnose` and `rewind why-failed`:
//! the "deepest concrete cause" of a nested failure tree, and a parser for Gradle's
//! standard console failure block(s) (`FAILURE: ...`, `* Where:`, `* What went wrong:`).

use serde::{Deserialize, Serialize};

/// Messages Gradle uses to wrap the real cause. They never are the root cause themselves.
const WRAPPER_PREFIXES: &[&str] = &[
    "Execution failed for task ",
    "A failure occurred while executing ",
    "Compilation failed; see the compiler error output for details",
    "Compilation error. See log",
    "Script compilation error",
    "A problem occurred evaluating ",
    "A problem occurred configuring ",
    "A problem occurred starting process ",
    "Could not resolve all files for configuration ",
    "Could not resolve all dependencies for configuration ",
    "Could not resolve all artifacts for configuration ",
    "Could not resolve all task dependencies for configuration ",
    "Failed to apply plugin",
    "There were failing tests",
];

/// True when `msg` is one of Gradle's wrapper messages rather than a concrete cause.
pub fn is_wrapper_message(msg: &str) -> bool {
    let msg = msg.trim();
    WRAPPER_PREFIXES.iter().any(|p| msg.starts_with(p))
}

/// A node of a nested failure tree (`failures[].causes[]` in `failure-report.json`).
pub trait CauseNode: Sized {
    /// Candidate texts of this node, most specific first (e.g. `message`, `description`).
    fn texts(&self) -> Vec<&str>;
    /// Nested causes.
    fn children(&self) -> &[Self];
}

/// Deepest non-wrapper message in a failure tree, with its depth (0 = `node` itself).
/// Multi-line texts (descriptions carrying a stack trace) contribute their first line only.
/// Among equally deep candidates the first one in document order wins.
pub fn deepest_concrete<T: CauseNode>(node: &T) -> Option<(usize, &str)> {
    let mut best: Option<(usize, &str)> = None;
    for child in node.children() {
        if let Some((depth, msg)) = deepest_concrete(child) {
            if best.is_none_or(|(d, _)| depth + 1 > d) {
                best = Some((depth + 1, msg));
            }
        }
    }
    if best.is_some() {
        return best;
    }
    node.texts()
        .into_iter()
        .map(|t| t.lines().next().unwrap_or("").trim())
        .find(|msg| !msg.is_empty() && !is_wrapper_message(msg))
        .map(|msg| (0, msg))
}

/// Deepest concrete cause across several sibling trees (e.g. a task's `failures` list).
pub fn deepest_concrete_in<T: CauseNode>(nodes: &[T]) -> Option<&str> {
    let mut best: Option<(usize, &str)> = None;
    for n in nodes {
        if let Some((d, m)) = deepest_concrete(n) {
            if best.is_none_or(|(bd, _)| d > bd) {
                best = Some((d, m));
            }
        }
    }
    best.map(|(_, m)| m)
}

/// `* Where:` location of a Gradle failure.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct GradleWhere {
    /// `Script`, `Build file`, `Settings file`, `Initialization script`, ...
    pub kind: String,
    pub file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
}

impl GradleWhere {
    /// `file:line` (or just `file`).
    pub fn display(&self) -> String {
        match self.line {
            Some(l) => format!("{}:{l}", self.file),
            None => self.file.clone(),
        }
    }
}

/// One `file:line: error: msg` compiler diagnostic from the console log.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CompilerError {
    pub file: String,
    pub line: u32,
    pub message: String,
}

impl CompilerError {
    pub fn display(&self) -> String {
        format!("{}:{}: {}", self.file, self.line, self.message)
    }
}

/// One failure from Gradle's console failure block.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct GradleLogFailure {
    /// Task from `Execution failed for task ':x'.` (absent for configuration-time failures).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_path: Option<String>,
    #[serde(rename = "where", skip_serializing_if = "Option::is_none")]
    pub where_location: Option<GradleWhere>,
    /// The `* What went wrong:` cause chain, outermost first, `> ` markers removed.
    pub what_went_wrong: Vec<String>,
    /// Deepest concrete line of the chain.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root_cause: Option<String>,
    /// `dependency_not_found`, `dependency_resolution_network`, `compilation`,
    /// `script_evaluation`, `missing_file`, `missing_class`, `task_failure` or `generic`.
    pub kind: String,
    /// Continuation lines of the chain (e.g. `Searched in the following locations:` entries).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub details: Vec<String>,
}

/// Everything recovered from a Gradle console log.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct GradleLogAnalysis {
    /// `FAILURE: Build ...`, `BUILD FAILED` or a `> Task :x FAILED` header was seen.
    pub build_failed: bool,
    /// `BUILD SUCCESSFUL` was seen.
    pub build_succeeded: bool,
    pub failures: Vec<GradleLogFailure>,
    /// Tasks from `> Task :x FAILED` headers, in order.
    pub failed_task_headers: Vec<String>,
    /// Compiler errors (first [`MAX_COMPILER_ERRORS`]).
    pub compiler_errors: Vec<CompilerError>,
    /// Total compiler errors seen (may exceed `compiler_errors.len()`).
    pub compiler_error_count: usize,
    /// Failure-relevant text only: failure blocks (minus `* Try:`), failed task output
    /// sections, failed test output and compiler errors. Empty for a passing log.
    pub relevant_text: String,
}

/// Cap on compiler errors kept per log.
pub const MAX_COMPILER_ERRORS: usize = 5;

/// A task's forked worker process that died (Gradle worker daemon or test worker JVM).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct WorkerExit {
    /// `Gradle Worker Daemon 1`, `test worker JVM (Gradle Test Executor 1)`, ...
    pub process: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// `crashDiagnostics.crashKind` (e.g. `sigterm`, `oom`, `hs_err`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crash_kind: Option<String>,
    /// Heap/stack options the worker ran with (from `processLedger[].argv`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub jvm_args: Vec<String>,
    /// HTML test report named by Gradle (`There were failing tests. See the report at: ...`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_report: Option<String>,
}

/// Frames kept under each `Caused by:` line when a stack trace is truncated.
pub const FRAMES_PER_CAUSE: usize = 2;

/// Truncate a stack trace to `max_frames` lines from the top, but keep every `Caused by:` /
/// `Suppressed:` line below the cut plus its first [`FRAMES_PER_CAUSE`] frames, so the real
/// cause of a wrapped exception survives. Returns the kept text and the number of omitted lines.
pub fn truncate_stack_keep_causes(lines: &[&str], max_frames: usize) -> (String, usize) {
    if lines.len() <= max_frames {
        return (lines.join("\n"), 0);
    }
    let mut kept: Vec<&str> = lines[..max_frames].to_vec();
    let mut omitted = 0usize;
    let mut frames_after_cause: Option<usize> = None;
    for &line in &lines[max_frames..] {
        let t = line.trim_start();
        if t.starts_with("Caused by:") || t.starts_with("Suppressed:") {
            kept.push(line);
            frames_after_cause = Some(0);
        } else if let Some(n) = frames_after_cause.filter(|n| *n < FRAMES_PER_CAUSE) {
            kept.push(line);
            frames_after_cause = Some(n + 1);
        } else {
            omitted += 1;
        }
    }
    (kept.join("\n"), omitted)
}

/// Message of the deepest `Caused by:` in a stack trace (`Caused by: ` prefix removed).
pub fn deepest_caused_by(trace: &str) -> Option<String> {
    trace
        .lines()
        .filter_map(|l| l.trim_start().strip_prefix("Caused by:"))
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty())
        .next_back()
}

/// Gradle's pseudo-test for a test worker failure (`Gradle Test Executor N` /
/// `failed to execute tests`): not a test that can be selected or re-run.
pub fn is_test_worker_pseudo_test(class_name: &str, method_name: &str) -> bool {
    class_name.trim().starts_with("Gradle Test Executor")
        || method_name.trim() == "failed to execute tests"
}

/// `Gradle worker process of :t was terminated by SIGTERM (exit 143) after 910 s`.
pub fn describe_worker_exit(
    task_path: &str,
    process: &str,
    exit_code: Option<i64>,
    signal: Option<&str>,
    duration_ms: Option<u64>,
) -> String {
    let how = match (signal.filter(|s| !s.is_empty()), exit_code) {
        (Some(sig), Some(code)) => format!("was terminated by {sig} (exit {code})"),
        (Some(sig), None) => format!("was terminated by {sig}"),
        (None, Some(code)) => format!("exited with code {code}"),
        (None, None) => "terminated abnormally".to_string(),
    };
    let after = duration_ms
        .map(|ms| format!(" after {} s", ms / 1000))
        .unwrap_or_default();
    format!("{process} of {task_path} {how}{after}")
}

/// Whether a `failure-report.json` belongs to the build that produced `body`. A Layer 0 report
/// announces itself in the console (`[rewind-diagnose] Failure report: ...`); otherwise the
/// report is stale when the log shows a failed build that never mentions any task the report
/// lists as failed (e.g. a configuration-time failure next to the previous build's report).
pub fn report_matches_log(la: &GradleLogAnalysis, body: &str, report_failed_tasks: &[String]) -> bool {
    if body.contains("[rewind-diagnose] Failure report:") || !la.build_failed {
        return true;
    }
    if report_failed_tasks.is_empty() {
        return true;
    }
    // Only a complete failure block (`* What went wrong:`) that names its own cause can
    // contradict the report; a truncated or fragmentary log proves nothing either way.
    if !la.failures.iter().any(|f| !f.what_went_wrong.is_empty()) {
        return true;
    }
    report_failed_tasks.iter().any(|t| {
        body.contains(&format!("> Task {t}"))
            || body.contains(&format!("task '{t}'"))
            || la.failed_task_headers.iter().any(|h| h == t)
    })
}

impl GradleLogAnalysis {
    /// The part of `body` that keyword failure signatures may be applied to: only the
    /// failure-relevant text of a failed build, nothing of a passing build, and the whole text
    /// of a log fragment that shows neither outcome (e.g. a pasted stack trace).
    pub fn signature_text<'a>(&'a self, body: &'a str) -> Option<&'a str> {
        if self.build_failed {
            (!self.relevant_text.trim().is_empty()).then_some(self.relevant_text.as_str())
        } else if self.build_succeeded {
            None
        } else {
            Some(body)
        }
    }

    /// Failure block entry for `task_path`, if any.
    pub fn failure_for_task(&self, task_path: &str) -> Option<&GradleLogFailure> {
        self.failures
            .iter()
            .find(|f| f.task_path.as_deref() == Some(task_path))
    }
}

fn parse_where(line: &str) -> Option<GradleWhere> {
    let line = line.trim();
    let open = line.find('\'')?;
    let close = open + 1 + line[open + 1..].find('\'')?;
    let kind = line[..open].trim().to_string();
    let file = line[open + 1..close].to_string();
    let rest = &line[close + 1..];
    let line_no = rest
        .split_once("line:")
        .and_then(|(_, n)| n.trim().split_whitespace().next())
        .and_then(|n| n.parse().ok());
    Some(GradleWhere {
        kind,
        file,
        line: line_no,
    })
}

fn task_from_execution_failed(msg: &str) -> Option<String> {
    let rest = msg.trim().strip_prefix("Execution failed for task ")?;
    let start = rest.find('\'')?;
    let end = start + 1 + rest[start + 1..].find('\'')?;
    Some(rest[start + 1..end].to_string())
}

/// `> Task :x FAILED` -> `:x`.
fn failed_task_header(line: &str) -> Option<&str> {
    let rest = line.trim().strip_prefix("> Task ")?;
    let mut toks = rest.split_whitespace();
    let task = toks.next()?;
    (task.starts_with(':') && toks.any(|t| t == "FAILED")).then_some(task)
}

/// `/a/B.java:17: error: msg`, `e: file:///a/B.kt:12:5 msg`, `e: /a/B.kt: (12, 5): msg`.
pub fn parse_compiler_error(line: &str) -> Option<CompilerError> {
    let t = line.trim();
    if let Some(rest) = t.strip_prefix("e: ") {
        let rest = rest.trim_start_matches("file://");
        // Kotlin 1.x: `/a/B.kt: (12, 5): msg`
        if let Some((file, tail)) = rest.split_once(": (") {
            let (pos, msg) = tail.split_once("): ")?;
            let line_no = pos.split(',').next()?.trim().parse().ok()?;
            return Some(CompilerError {
                file: file.to_string(),
                line: line_no,
                message: msg.trim().to_string(),
            });
        }
        // Kotlin 2.x: `/a/B.kt:12:5 msg`
        let (loc, msg) = rest.split_once(' ')?;
        let mut parts = loc.rsplitn(3, ':');
        let _col = parts.next()?;
        let line_no = parts.next()?.parse().ok()?;
        let file = parts.next()?;
        return Some(CompilerError {
            file: file.to_string(),
            line: line_no,
            message: msg.trim().to_string(),
        });
    }
    let idx = t.find(": error: ")?;
    let (loc, msg) = (&t[..idx], &t[idx + ": error: ".len()..]);
    let (file, line_no) = loc.rsplit_once(':')?;
    let line_no: u32 = line_no.parse().ok()?;
    if !(file.ends_with(".java")
        || file.ends_with(".kt")
        || file.ends_with(".groovy")
        || file.ends_with(".scala"))
    {
        return None;
    }
    Some(CompilerError {
        file: file.to_string(),
        line: line_no,
        message: msg.trim().to_string(),
    })
}

/// Classify a failure from its own cause chain (never from keywords elsewhere in the log).
fn classify_failure(f: &GradleLogFailure, has_compiler_errors: bool) -> String {
    let chain = f.what_went_wrong.join("\n");
    if (chain.contains("Gradle Test Executor")
        && chain.contains("finished with non-zero exit value"))
        || chain.contains("Could not complete execution for Gradle Test Executor")
    {
        return "test_worker_crash".to_string();
    }
    if chain.contains("Failed to run Gradle Worker Daemon")
        || chain.contains("finished with non-zero exit value")
        || chain.contains("Gradle build daemon disappeared unexpectedly")
    {
        return "worker_crash".to_string();
    }
    let all = format!("{chain}\n{}", f.details.join("\n"));
    let lower = all.to_ascii_lowercase();
    let network = [
        "received status code",
        "status code 4",
        "status code 5",
        "connection refused",
        "connect timed out",
        "read timed out",
        "unknownhostexception",
        "unknown host",
        "could not get '",
        "could not head '",
        "sslhandshakeexception",
        "no route to host",
    ]
    .iter()
    .any(|k| lower.contains(k));
    let dependency = chain.contains("Could not find ")
        || chain.contains("Could not resolve all ")
        || chain.contains("Could not resolve ");
    if dependency && network {
        return "dependency_resolution_network".to_string();
    }
    if chain.contains("Could not find ") && chain.contains("Could not resolve all ") {
        return "dependency_not_found".to_string();
    }
    if dependency {
        return "dependency_not_found".to_string();
    }
    if chain.contains("Compilation failed")
        || chain.contains("Compilation error")
        || chain.contains("Script compilation error")
        || (has_compiler_errors
            && f.task_path.as_deref().is_some_and(|t| {
                let leaf = t.rsplit(':').next().unwrap_or(t);
                leaf.starts_with("compile")
            }))
    {
        return "compilation".to_string();
    }
    let root = f.root_cause.as_deref().unwrap_or("");
    if root.contains("ClassNotFoundException")
        || root.contains("NoClassDefFoundError")
        || root.contains("class not found")
    {
        return "missing_class".to_string();
    }
    if root.contains("(No such file or directory)")
        || root.contains("(The system cannot find the")
        || root.contains("NoSuchFileException")
        || root.contains("FileNotFoundException")
        || root.contains("does not exist")
    {
        return "missing_file".to_string();
    }
    if f.task_path.is_none()
        && (chain.contains("A problem occurred evaluating ")
            || chain.contains("A problem occurred configuring ")
            || chain.contains("Could not get unknown property")
            || chain.contains("Could not find method")
            || chain.contains("Plugin [id:")
            || f.where_location.as_ref().is_some_and(|w| {
                w.kind.contains("Build file") || w.kind.contains("Settings file")
            }))
    {
        return "script_evaluation".to_string();
    }
    if f.task_path.is_some() {
        "task_failure".to_string()
    } else {
        "generic".to_string()
    }
}

/// All messages of a failure tree in document order (first line of each), outermost first.
pub fn flatten_chain<T: CauseNode>(nodes: &[T]) -> Vec<String> {
    fn walk<T: CauseNode>(n: &T, out: &mut Vec<String>) {
        if let Some(first) = n
            .texts()
            .into_iter()
            .map(|t| t.lines().next().unwrap_or("").trim())
            .find(|t| !t.is_empty())
        {
            if !out.iter().any(|o| o == first) {
                out.push(first.to_string());
            }
        }
        for c in n.children() {
            walk(c, out);
        }
    }
    let mut out = Vec::new();
    for n in nodes {
        walk(n, &mut out);
    }
    out
}

/// Root-cause kind (see [`GradleLogFailure::kind`]) for a cause chain recovered from a
/// `failure-report.json` rather than from the console log.
pub fn classify_cause_chain(
    task_path: Option<&str>,
    chain: &[String],
    root_cause: Option<&str>,
    has_compiler_errors: bool,
) -> String {
    let f = GradleLogFailure {
        task_path: task_path.map(str::to_string),
        what_went_wrong: chain.to_vec(),
        root_cause: root_cause.map(str::to_string),
        ..GradleLogFailure::default()
    };
    classify_failure(&f, has_compiler_errors)
}

fn finish_failure(f: &mut GradleLogFailure, has_compiler_errors: bool) {
    // Root cause: deepest non-wrapper chain entry; depth is the entry index (each `> ` level
    // nests one deeper in Gradle's rendering).
    f.root_cause = f
        .what_went_wrong
        .iter()
        .rev()
        .find(|m| !is_wrapper_message(m))
        .cloned();
    if f.task_path.is_none() {
        f.task_path = f
            .what_went_wrong
            .first()
            .and_then(|m| task_from_execution_failed(m));
    }
    f.kind = classify_failure(f, has_compiler_errors);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    None,
    Where,
    WhatWentWrong,
    Skip,
}

/// Parse a Gradle console log into structured failures. Pure text processing.
pub fn parse_gradle_log(body: &str) -> GradleLogAnalysis {
    let mut out = GradleLogAnalysis::default();
    let mut relevant: Vec<&str> = Vec::new();
    let mut current: Option<GradleLogFailure> = None;
    let mut done: Vec<GradleLogFailure> = Vec::new();
    let mut section = Section::None;
    let mut in_block = false;
    let mut in_failed_task_output = false;
    let mut in_failed_test_output = false;

    for raw in body.lines() {
        let line = raw.trim_end_matches('\r');
        let t = line.trim();

        if t.starts_with("BUILD SUCCESSFUL") {
            out.build_succeeded = true;
        }
        // javac's `  symbol:   method nextt()` detail line belongs to the previous error.
        if let Some(sym) = t
            .strip_prefix("symbol:")
            .filter(|_| out.compiler_error_count == out.compiler_errors.len())
        {
            if let Some(last) = out.compiler_errors.last_mut() {
                if !last.message.contains("(symbol:") {
                    last.message = format!("{} (symbol: {})", last.message, sym.trim());
                }
            }
        }
        if let Some(ce) = parse_compiler_error(line) {
            out.compiler_error_count += 1;
            if out.compiler_errors.len() < MAX_COMPILER_ERRORS {
                out.compiler_errors.push(ce);
            }
            relevant.push(line);
            continue;
        }

        // Task headers delimit task output sections.
        if t.starts_with("> Task ") {
            in_failed_test_output = false;
            if let Some(task) = failed_task_header(t) {
                out.build_failed = true;
                if !out.failed_task_headers.iter().any(|x| x == task) {
                    out.failed_task_headers.push(task.to_string());
                }
                in_failed_task_output = true;
                relevant.push(line);
            } else {
                in_failed_task_output = false;
            }
            continue;
        }

        if t.starts_with("FAILURE: Build") {
            out.build_failed = true;
            in_block = true;
            in_failed_task_output = false;
            in_failed_test_output = false;
            section = Section::None;
            relevant.push(line);
            if t.starts_with("FAILURE: Build failed with an exception") {
                if let Some(mut f) = current.take() {
                    finish_failure(&mut f, false);
                    done.push(f);
                }
                current = Some(GradleLogFailure::default());
            }
            continue;
        }
        if t.starts_with("BUILD FAILED") {
            out.build_failed = true;
            relevant.push(line);
            in_block = false;
            section = Section::None;
            continue;
        }
        if t.to_ascii_lowercase().contains("daemon disappeared unexpectedly") {
            out.build_failed = true;
            relevant.push(line);
            continue;
        }

        if in_block {
            // `N: Task failed with an exception.` starts the next numbered failure.
            if let Some((num, rest)) = t.split_once(": ") {
                if !num.is_empty()
                    && num.chars().all(|c| c.is_ascii_digit())
                    && rest.contains("failed with an exception")
                {
                    if let Some(mut f) = current.take() {
                        finish_failure(&mut f, false);
                        done.push(f);
                    }
                    current = Some(GradleLogFailure::default());
                    section = Section::None;
                    relevant.push(line);
                    continue;
                }
            }
            if t.starts_with("* ") {
                section = match t {
                    "* Where:" => Section::Where,
                    "* What went wrong:" => Section::WhatWentWrong,
                    // `--stacktrace` output belongs to the failure.
                    "* Exception is:" => Section::None,
                    _ => Section::Skip,
                };
                if section != Section::Skip {
                    relevant.push(line);
                }
                continue;
            }
            if t.starts_with("=====") || t.starts_with("-----") {
                section = Section::None;
                continue;
            }
            match section {
                Section::Where if !t.is_empty() => {
                    if let Some(f) = current.as_mut() {
                        if f.where_location.is_none() {
                            f.where_location = parse_where(t);
                        }
                    }
                    relevant.push(line);
                }
                Section::WhatWentWrong if !t.is_empty() => {
                    relevant.push(line);
                    let f = current.get_or_insert_with(GradleLogFailure::default);
                    if let Some(rest) = t.strip_prefix('>') {
                        f.what_went_wrong.push(rest.trim().to_string());
                    } else if f.what_went_wrong.is_empty() {
                        f.what_went_wrong.push(t.to_string());
                    } else {
                        f.details.push(t.trim_start_matches("- ").to_string());
                    }
                }
                // Unsectioned text inside the block (and `* Exception is:` traces) is part of
                // the failure; `* Try:` / `* Get more help` sections are not.
                Section::None if !t.is_empty() => relevant.push(line),
                _ => {}
            }
            continue;
        }

        // Failed test output: `FooTest > bar() FAILED` followed by indented lines.
        if t.ends_with(" FAILED") && t.contains(" > ") {
            out.build_failed = true;
            in_failed_test_output = true;
            relevant.push(line);
            continue;
        }
        if in_failed_test_output {
            if line.starts_with(' ') || line.starts_with('\t') {
                relevant.push(line);
                continue;
            }
            in_failed_test_output = false;
        }
        if in_failed_task_output {
            relevant.push(line);
        }
    }
    if let Some(f) = current.take() {
        done.push(f);
    }
    let has_compiler_errors = out.compiler_error_count > 0;
    for mut f in done {
        if f.what_went_wrong.is_empty() && f.where_location.is_none() {
            continue;
        }
        finish_failure(&mut f, has_compiler_errors);
        out.failures.push(f);
    }
    out.relevant_text = relevant.join("\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Node {
        message: Option<&'static str>,
        description: Option<&'static str>,
        causes: Vec<Node>,
    }

    impl CauseNode for Node {
        fn texts(&self) -> Vec<&str> {
            [self.message, self.description].into_iter().flatten().collect()
        }
        fn children(&self) -> &[Self] {
            &self.causes
        }
    }

    fn n(message: &'static str, causes: Vec<Node>) -> Node {
        Node {
            message: Some(message),
            description: None,
            causes,
        }
    }

    #[test]
    fn deepest_concrete_skips_wrappers_and_prefers_depth() {
        let tree = n(
            "Execution failed for task ':verifyBuildInfo'.",
            vec![n(
                "Cannot read build info: /w/build/geninfo/build-info.properties (No such file or directory)",
                vec![],
            )],
        );
        assert_eq!(
            deepest_concrete(&tree),
            Some((
                1,
                "Cannot read build info: /w/build/geninfo/build-info.properties (No such file or directory)"
            ))
        );
        // Three levels: wrapper -> concrete -> deeper concrete; deepest wins.
        let deep = n(
            "A failure occurred while executing com.Foo",
            vec![n("outer concrete", vec![n("inner concrete", vec![])])],
        );
        assert_eq!(deepest_concrete(&deep), Some((2, "inner concrete")));
        // Only wrappers: no concrete cause.
        let wrappers = n(
            "Execution failed for task ':compileJava'.",
            vec![n("Compilation failed; see the compiler error output for details.", vec![])],
        );
        assert_eq!(deepest_concrete(&wrappers), None);
        // Description stack traces contribute their first line only.
        let desc = Node {
            message: None,
            description: Some("java.lang.IllegalStateException: boom\n\tat a.B.c(B.java:1)"),
            causes: vec![],
        };
        assert_eq!(
            deepest_concrete(&desc),
            Some((0, "java.lang.IllegalStateException: boom"))
        );
        assert_eq!(
            deepest_concrete_in(&[deep, tree]),
            Some("inner concrete")
        );
    }

    const MISSING_FILE_LOG: &str = "> Task :verifyBuildInfo FAILED\n\
[rewind-diagnose] Failure report: file:///w/build/reports/rewind/failure-report.json\n\
\n\
FAILURE: Build failed with an exception.\n\
\n\
* Where:\n\
Script '/w/inject.gradle' line: 16\n\
\n\
* What went wrong:\n\
Execution failed for task ':verifyBuildInfo'.\n\
> Cannot read build info: /w/build/geninfo/build-info.properties (No such file or directory)\n\
\n\
* Try:\n\
> Run with --stacktrace option to get the stack trace.\n\
\n\
BUILD FAILED in 9s\n";

    #[test]
    fn parses_single_failure_block_with_where_and_root_cause() {
        let a = parse_gradle_log(MISSING_FILE_LOG);
        assert!(a.build_failed);
        assert!(!a.build_succeeded);
        assert_eq!(a.failed_task_headers, vec![":verifyBuildInfo"]);
        assert_eq!(a.failures.len(), 1);
        let f = &a.failures[0];
        assert_eq!(f.task_path.as_deref(), Some(":verifyBuildInfo"));
        assert_eq!(
            f.where_location,
            Some(GradleWhere {
                kind: "Script".into(),
                file: "/w/inject.gradle".into(),
                line: Some(16)
            })
        );
        assert_eq!(
            f.root_cause.as_deref(),
            Some("Cannot read build info: /w/build/geninfo/build-info.properties (No such file or directory)")
        );
        assert_eq!(f.kind, "missing_file");
        assert!(!a.relevant_text.contains("--stacktrace"), "* Try: is not relevant");
    }

    #[test]
    fn parses_multi_failure_block() {
        let log = "FAILURE: Build completed with 2 failures.\n\
\n\
1: Task failed with an exception.\n\
-----------\n\
* What went wrong:\n\
Execution failed for task ':a:compileJava'.\n\
> Compilation failed; see the compiler error output for details.\n\
\n\
* Try:\n\
> Run with --stacktrace option to get the stack trace.\n\
==============================================================================\n\
\n\
2: Task failed with an exception.\n\
-----------\n\
* Where:\n\
Build file '/w/b/build.gradle' line: 7\n\
\n\
* What went wrong:\n\
Execution failed for task ':b:gen'.\n\
> java.io.FileNotFoundException: /w/b/in.txt (No such file or directory)\n\
\n\
==============================================================================\n\
\n\
BUILD FAILED in 2s\n";
        let a = parse_gradle_log(log);
        assert_eq!(a.failures.len(), 2);
        assert_eq!(a.failures[0].task_path.as_deref(), Some(":a:compileJava"));
        assert_eq!(a.failures[0].kind, "compilation");
        assert_eq!(a.failures[0].root_cause, None);
        assert_eq!(a.failures[1].task_path.as_deref(), Some(":b:gen"));
        assert_eq!(
            a.failures[1].where_location.as_ref().map(GradleWhere::display),
            Some("/w/b/build.gradle:7".to_string())
        );
        assert_eq!(a.failures[1].kind, "missing_file");
        assert_eq!(
            a.failure_for_task(":b:gen").and_then(|f| f.root_cause.as_deref()),
            Some("java.io.FileNotFoundException: /w/b/in.txt (No such file or directory)")
        );
    }

    #[test]
    fn parses_configuration_failure_without_task() {
        let log = "\nFAILURE: Build failed with an exception.\n\n* Where:\nBuild file '/w/app/build.gradle' line: 42\n\n* What went wrong:\nA problem occurred evaluating root project 'app'.\n> Could not get unknown property 'releaseVersion' for root project 'app' of type org.gradle.api.Project.\n\n* Try:\n> Run with --stacktrace option to get the stack trace.\n\nBUILD FAILED in 1s\n";
        let a = parse_gradle_log(log);
        assert!(a.build_failed);
        assert_eq!(a.failures.len(), 1);
        let f = &a.failures[0];
        assert_eq!(f.task_path, None);
        assert_eq!(f.kind, "script_evaluation");
        assert_eq!(
            f.root_cause.as_deref(),
            Some("Could not get unknown property 'releaseVersion' for root project 'app' of type org.gradle.api.Project.")
        );
        assert_eq!(f.where_location.as_ref().and_then(|w| w.line), Some(42));
    }

    #[test]
    fn parses_dependency_not_found_and_compiler_errors() {
        let baddep = "> Task :compileJava FAILED\n\nFAILURE: Build failed with an exception.\n\n* What went wrong:\nExecution failed for task ':compileJava'.\n> Could not resolve all files for configuration ':compileClasspath'.\n   > Could not find com.example:does-not-exist:1.2.3.\n     Searched in the following locations:\n       - https://repo.maven.apache.org/maven2/com/example/does-not-exist/1.2.3/does-not-exist-1.2.3.pom\n     Required by:\n         root project :\n\n* Try:\n> Run with --stacktrace option to get the stack trace.\n\nBUILD FAILED in 2s\n";
        let a = parse_gradle_log(baddep);
        let f = &a.failures[0];
        assert_eq!(f.kind, "dependency_not_found");
        assert_eq!(
            f.root_cause.as_deref(),
            Some("Could not find com.example:does-not-exist:1.2.3.")
        );
        assert!(f.details.iter().any(|d| d.starts_with("https://repo.maven.apache.org/")));

        let compile = "> Task :core:compileJava FAILED\n/w/core/src/main/java/a/B.java:17: error: incompatible types: String cannot be converted to int\n        int x = \"s\";\n                ^\n1 error\n\nFAILURE: Build failed with an exception.\n\n* What went wrong:\nExecution failed for task ':core:compileJava'.\n> Compilation failed; see the compiler error output for details.\n\nBUILD FAILED in 3s\n";
        let a = parse_gradle_log(compile);
        assert_eq!(a.failures[0].kind, "compilation");
        assert_eq!(a.compiler_error_count, 1);
        assert_eq!(
            a.compiler_errors[0].display(),
            "/w/core/src/main/java/a/B.java:17: incompatible types: String cannot be converted to int"
        );
        assert_eq!(
            parse_compiler_error("e: file:///w/A.kt:12:5 Unresolved reference: foo"),
            Some(CompilerError {
                file: "/w/A.kt".into(),
                line: 12,
                message: "Unresolved reference: foo".into()
            })
        );
        assert_eq!(
            parse_compiler_error("e: /w/A.kt: (3, 7): Unresolved reference: bar")
                .map(|c| c.line),
            Some(3)
        );
        // A Kotlin warning is not an error.
        assert_eq!(
            parse_compiler_error("w: file:///w/app/src/main/kotlin/ErrorMapper.kt:12:5 Parameter 'error' is never used"),
            None
        );
    }

    #[test]
    fn passing_log_has_no_failure_and_no_relevant_text() {
        let healthy = "> Task :compileKotlin\nw: file:///w/app/src/main/kotlin/ErrorMapper.kt:12:5 Parameter 'error' is never used\n> Task :test\nMetaspaceUsageTest > reportsMetaspace() PASSED\nLatencyTest > p99 percentile under 5ms PASSED\nRetryTest > logs \"Could not resolve host, retrying\" PASSED\nOutOfMemoryErrorHandlerTest > handles java.lang.OutOfMemoryError: Java heap space PASSED\nConnectionTest > Connection refused is retried PASSED\n> Task :jmh\nResult \"Bench.run\": 99.9th percentile 12.3 ns/op\nBUILD SUCCESSFUL in 12s\n7 actionable tasks: 7 executed\n";
        let a = parse_gradle_log(healthy);
        assert!(!a.build_failed);
        assert!(a.build_succeeded);
        assert!(a.failures.is_empty());
        assert!(a.relevant_text.is_empty(), "{}", a.relevant_text);
    }

    #[test]
    fn truncation_keeps_caused_by_sections_and_deepest_cause() {
        let mut lines = vec!["org.gradle.api.internal.tasks.testing.TestSuiteExecutionException: Could not complete execution for Gradle Test Executor 1."];
        let frames: Vec<String> = (0..30).map(|i| format!("\tat a.B.m{i}(B.java:{i})")).collect();
        lines.extend(frames.iter().map(String::as_str));
        lines.push("Caused by: java.lang.IllegalStateException: wrapped");
        lines.extend(frames.iter().take(5).map(String::as_str));
        lines.push("Caused by: java.lang.OutOfMemoryError: Java heap space");
        lines.extend(frames.iter().take(5).map(String::as_str));
        let (kept, omitted) = truncate_stack_keep_causes(&lines, 15);
        assert!(kept.contains("Caused by: java.lang.IllegalStateException: wrapped"));
        assert!(kept.contains("Caused by: java.lang.OutOfMemoryError: Java heap space"));
        assert_eq!(kept.lines().count(), 15 + 2 * (1 + FRAMES_PER_CAUSE));
        assert_eq!(omitted, lines.len() - kept.lines().count());
        assert_eq!(
            deepest_caused_by(&kept).as_deref(),
            Some("java.lang.OutOfMemoryError: Java heap space")
        );
        assert!(is_test_worker_pseudo_test("Gradle Test Executor 1", "failed to execute tests"));
        assert!(!is_test_worker_pseudo_test("injtest.PortATest", "bindsFixedPort"));
    }

    #[test]
    fn worker_exit_and_stale_report_helpers() {
        assert_eq!(
            describe_worker_exit(":compileJava", "Gradle worker process", Some(143), Some("SIGTERM"), Some(910_154)),
            "Gradle worker process of :compileJava was terminated by SIGTERM (exit 143) after 910 s"
        );
        let ms = "> Task :compileJava FAILED\n\nFAILURE: Build failed with an exception.\n\n* What went wrong:\nExecution failed for task ':compileJava'.\n> Failed to run Gradle Worker Daemon\n   > Process 'Gradle Worker Daemon 1' finished with non-zero exit value 143\n\nBUILD FAILED in 15m 14s\n";
        assert_eq!(parse_gradle_log(ms).failures[0].kind, "worker_crash");

        // Configuration-time failure next to the previous build's report (:compileJava).
        let cf = "FAILURE: Build failed with an exception.\n\n* Where:\nScript '/w/inject.gradle' line: 133\n\n* What went wrong:\nA problem occurred evaluating script.\n> Could not get unknown property 'releaseSigningKeyId' for root project 'disruptor' of type org.gradle.api.Project.\n\nBUILD FAILED in 11s\n";
        let la = parse_gradle_log(cf);
        assert!(!report_matches_log(&la, cf, &[":compileJava".to_string()]));
        assert!(report_matches_log(&la, cf, &[]));
        let ce = "> Task :compileJava FAILED\n[rewind-diagnose] Failure report: file:///w/build/reports/rewind/failure-report.json\n\nBUILD FAILED in 15s\n";
        assert!(report_matches_log(&parse_gradle_log(ce), ce, &[":compileJava".to_string()]));
        // A fragment without a `* What went wrong:` block cannot contradict the report.
        let fragment = "FAILURE: Build failed with an exception.\nTimeout waiting to lock artifact cache.\n";
        assert!(report_matches_log(&parse_gradle_log(fragment), fragment, &[":app:compileJava".to_string()]));

        // javac symbol detail is attached to its error.
        let sym = "/w/RingBuffer.java:252: error: cannot find symbol\n    public long next()  { return sequencer.nextt(); }\n                                          ^\n  symbol:   method nextt()\n  location: variable sequencer of type Sequencer\n1 error\n";
        assert_eq!(
            parse_gradle_log(sym).compiler_errors[0].display(),
            "/w/RingBuffer.java:252: cannot find symbol (symbol: method nextt())"
        );
    }

    #[test]
    fn failed_log_relevant_text_excludes_passing_test_lines() {
        let log = "> Task :test\nMetaspaceUsageTest > reportsMetaspace() PASSED\nLatencyTest > p99 percentile under 5ms PASSED\nCounterTest > increments() FAILED\n    java.lang.AssertionError: expected:<2> but was:<1>\n        at CounterTest.increments(CounterTest.java:9)\n\n2 tests completed, 1 failed\n> Task :test FAILED\n\nFAILURE: Build failed with an exception.\n\n* What went wrong:\nExecution failed for task ':test'.\n> There were failing tests. See the report at: file:///w/build/reports/tests/test/index.html\n\nBUILD FAILED in 4s\n";
        let a = parse_gradle_log(log);
        assert!(a.build_failed);
        assert!(a.relevant_text.contains("expected:<2> but was:<1>"));
        assert!(!a.relevant_text.contains("Metaspace"));
        assert!(!a.relevant_text.contains("percentile"));
        assert_eq!(a.failures[0].task_path.as_deref(), Some(":test"));
    }
}
