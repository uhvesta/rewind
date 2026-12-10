use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

/// High-level classification of a failure signature matched from build/test logs.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignatureCategory {
    Infra,
    Code,
}

/// A deterministic knowledge-base match extracted from failure logs, task errors, or stack traces.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogSignatureMatch {
    pub id: String,
    pub category: SignatureCategory,
    pub label: String,
    pub matched_text: String,
    pub source: String,
    pub remediation: String,
    pub next_commands: Vec<String>,
}

const MAX_MATCHED_TEXT_LEN: usize = 240;

fn truncate_line(line: &str) -> String {
    let trimmed = line.trim();
    if trimmed.len() <= MAX_MATCHED_TEXT_LEN {
        return trimmed.to_string();
    }
    let mut end = MAX_MATCHED_TEXT_LEN;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &trimmed[..end])
}

fn contains_any_ascii_ci(haystack_lower: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| haystack_lower.contains(n))
}

fn contains_http_status_code(line_lower: &str) -> bool {
    const CODES: [&str; 3] = ["502", "503", "504"];
    for code in CODES {
        if line_lower.contains(&format!("received status code {code}"))
            || line_lower.contains(&format!("status code: {code}"))
            || line_lower.contains(&format!("http {code}"))
            || line_lower.contains(&format!("status {code}"))
            || line_lower.contains(&format!("{code} bad gateway"))
            || line_lower.contains(&format!("{code} service unavailable"))
            || line_lower.contains(&format!("{code} gateway timeout"))
        {
            return true;
        }
    }
    false
}

fn is_os_oom_exit_137(line_lower: &str) -> bool {
    if contains_any_ascii_ci(
        line_lower,
        &[
            "exit value 137",
            "exit code 137",
            "exited with 137",
            "returned 137",
            "sigkill",
            "oom-killer",
            "killed process",
        ],
    ) {
        return true;
    }
    // Match OS "Out of memory" messages without colliding with JVM java.lang.OutOfMemoryError.
    line_lower.contains("out of memory") && !line_lower.contains("outofmemoryerror")
}

fn is_jvm_oom(line_lower: &str) -> bool {
    contains_any_ascii_ci(
        line_lower,
        &[
            "outofmemoryerror",
            "java heap space",
            "metaspace",
            "gc overhead limit exceeded",
        ],
    )
}

fn match_abi_keyword<'a>(line: &'a str) -> Option<&'static str> {
    const KEYWORDS: [&str; 5] = [
        "NoSuchMethodError",
        "NoSuchFieldError",
        "ClassNotFoundException",
        "NoClassDefFoundError",
        "LinkageError",
    ];
    KEYWORDS.into_iter().find(|kw| line.contains(kw))
}

fn extract_abi_symbol(line: &str, keyword: &str) -> Option<String> {
    let idx = line.find(keyword)?;
    let after = line[idx + keyword.len()..].trim_start();
    let after = after.strip_prefix(':')?.trim_start();
    if after.is_empty() {
        return None;
    }

    // Handle quoted NoSuchMethodError format: `'void com.example.Foo.bar(int)'`
    let candidate = if let Some(rest) = after.strip_prefix('\'') {
        let inner = rest.split('\'').next().unwrap_or(rest).trim();
        let without_parens = inner.split('(').next().unwrap_or(inner).trim();
        without_parens.split_whitespace().last().unwrap_or(without_parens)
    } else {
        let token = after.split_whitespace().next().unwrap_or(after);
        let token = token.trim_matches(|c: char| c == '"' || c == '\'' || c == ',' || c == ';');
        token.split('(').next().unwrap_or(token)
    };

    let normalized = candidate.replace('/', ".");
    let cleaned = normalized.trim_matches('.');
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned.to_string())
    }
}

fn classify_line(line: &str, source: &str, proj: &str) -> Option<LogSignatureMatch> {
    let lower = line.to_ascii_lowercase();

    if lower.contains("timeout waiting to lock") {
        return Some(LogSignatureMatch {
            id: "gradle_lock_timeout".to_string(),
            category: SignatureCategory::Infra,
            label: "Gradle Lock Timeout".to_string(),
            matched_text: truncate_line(line),
            source: source.to_string(),
            remediation: "Another Gradle process or stale daemon is holding the cache/wrapper lock. Stop daemons and retry.".to_string(),
            next_commands: vec![
                "./gradlew --stop".to_string(),
                format!("rewind why-failed --dir {proj}"),
            ],
        });
    }

    if contains_http_status_code(&lower)
        || contains_any_ascii_ci(
            &lower,
            &[
                "could not resolve",
                "connection timed out",
                "unknownhostexception",
            ],
        )
    {
        return Some(LogSignatureMatch {
            id: "dependency_resolve_http_error".to_string(),
            category: SignatureCategory::Infra,
            label: "Dependency Resolution / Network Error".to_string(),
            matched_text: truncate_line(line),
            source: source.to_string(),
            remediation: "Remote artifact resolution failed (HTTP 502/503/504, timeout, or DNS failure). Run with --offline if cached or retry mirror.".to_string(),
            next_commands: vec![
                "./gradlew --offline".to_string(),
                format!("rewind why-failed --dir {proj}"),
            ],
        });
    }

    if lower.contains("gradle build daemon disappeared") {
        return Some(LogSignatureMatch {
            id: "gradle_daemon_disappeared".to_string(),
            category: SignatureCategory::Infra,
            label: "Gradle Daemon Disappeared".to_string(),
            matched_text: truncate_line(line),
            source: source.to_string(),
            remediation: "The Gradle daemon terminated unexpectedly. Re-run with --no-daemon to isolate memory or OS signal failures.".to_string(),
            next_commands: vec![
                "./gradlew --no-daemon".to_string(),
                format!("rewind why-failed --dir {proj}"),
            ],
        });
    }

    if is_os_oom_exit_137(&lower) {
        return Some(LogSignatureMatch {
            id: "oom_exit_137".to_string(),
            category: SignatureCategory::Infra,
            label: "OS Process Kill / Exit 137".to_string(),
            matched_text: truncate_line(line),
            source: source.to_string(),
            remediation: "A Gradle or worker process received SIGKILL (exit 137 / OS OOM killer). Disable daemon and cap worker parallelism.".to_string(),
            next_commands: vec![
                "./gradlew --no-daemon --max-workers=2".to_string(),
                format!("rewind why-failed --dir {proj}"),
            ],
        });
    }

    if is_jvm_oom(&lower) {
        return Some(LogSignatureMatch {
            id: "jvm_out_of_memory".to_string(),
            category: SignatureCategory::Infra,
            label: "JVM OutOfMemoryError".to_string(),
            matched_text: truncate_line(line),
            source: source.to_string(),
            remediation: "The JVM ran out of heap, metaspace, or GC budget. Increase -Xmx and reduce --max-workers=2.".to_string(),
            next_commands: vec![
                "./gradlew --no-daemon --max-workers=2 -Dorg.gradle.jvmargs=-Xmx2g".to_string(),
                format!("rewind why-failed --dir {proj}"),
            ],
        });
    }

    if let Some(kw) = match_abi_keyword(line) {
        let sym = extract_abi_symbol(line, kw).unwrap_or_else(|| "<symbol>".to_string());
        return Some(LogSignatureMatch {
            id: "classpath_abi_linkage".to_string(),
            category: SignatureCategory::Code,
            label: "Classpath / ABI Linkage Error".to_string(),
            matched_text: truncate_line(line),
            source: source.to_string(),
            remediation: "Classpath contains missing classes or ABI-incompatible dependency versions. Audit runtime vs compile classpaths.".to_string(),
            next_commands: vec![
                format!("rewind audit-classpath --dir {proj} --symbol {sym}"),
                format!("rewind why-failed --dir {proj}"),
            ],
        });
    }

    if contains_any_ascii_ci(
        &lower,
        &[
            "assertionerror",
            "assertionfailederror",
            "compilation failed",
        ],
    ) {
        return Some(LogSignatureMatch {
            id: "test_or_compile_failure".to_string(),
            category: SignatureCategory::Code,
            label: "Test Assertion or Compilation Failure".to_string(),
            matched_text: truncate_line(line),
            source: source.to_string(),
            remediation: "Build failed due to compilation error or test assertion failure. Inspect provenance and failing tasks/tests.".to_string(),
            next_commands: vec![format!("rewind why-failed --dir {proj}")],
        });
    }

    None
}

/// Classify failure log snippets and task/test messages against known Gradle & JVM signatures.
///
/// Matches are deduplicated deterministically by signature `id` and sorted by `(category, id)`
/// so infrastructure failures appear before code failures.
pub fn classify_failure_signatures(
    texts: &[(&str, &str)],
    project_dir: &Path,
) -> Vec<LogSignatureMatch> {
    let proj = project_dir.display().to_string();
    let mut by_key: BTreeMap<(SignatureCategory, String), LogSignatureMatch> = BTreeMap::new();

    for &(source, text) in texts {
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(m) = classify_line(trimmed, source, &proj) {
                let key = (m.category, m.id.clone());
                by_key.entry(key).or_insert(m);
            }
        }
    }

    by_key.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn proj() -> PathBuf {
        PathBuf::from("/workspace/demo")
    }

    #[test]
    fn classifies_gradle_lock_timeout() {
        let matches = classify_failure_signatures(
            &[(
                "build.log",
                "Timeout waiting to lock artifact cache (/Users/ci/.gradle/caches).",
            )],
            &proj(),
        );
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].id, "gradle_lock_timeout");
        assert_eq!(matches[0].category, SignatureCategory::Infra);
        assert!(matches[0].next_commands.contains(&"./gradlew --stop".to_string()));
        assert!(matches[0]
            .next_commands
            .iter()
            .any(|c| c.contains("rewind why-failed")));
    }

    #[test]
    fn classifies_dependency_resolve_http_errors() {
        let cases = [
            "Could not GET 'https://repo.example/a.pom'. Received status code 502 from server: Bad Gateway",
            "Received status code 503 from server: Service Unavailable",
            "HTTP 504 Gateway Timeout while fetching dependency",
            "Could not resolve com.example:lib:1.2.3.",
            "java.net.SocketTimeoutException: Connection timed out",
            "java.net.UnknownHostException: repo.maven.apache.org",
        ];
        for text in cases {
            let matches = classify_failure_signatures(&[("build.log", text)], &proj());
            assert_eq!(matches.len(), 1, "failed on: {text}");
            assert_eq!(matches[0].id, "dependency_resolve_http_error");
            assert_eq!(matches[0].category, SignatureCategory::Infra);
            assert!(matches[0]
                .next_commands
                .contains(&"./gradlew --offline".to_string()));
        }

        // Ensure unrelated numbers like 502 in assertions do not trigger HTTP 502.
        let non_http = classify_failure_signatures(
            &[("test", "expected: <502> but was: <501>")],
            &proj(),
        );
        assert!(non_http.is_empty());
    }

    #[test]
    fn classifies_daemon_disappeared() {
        let matches = classify_failure_signatures(
            &[(
                "build.log",
                "Gradle build daemon disappeared unexpectedly (it may have been killed or may have crashed)",
            )],
            &proj(),
        );
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].id, "gradle_daemon_disappeared");
        assert_eq!(matches[0].category, SignatureCategory::Infra);
        assert!(matches[0]
            .next_commands
            .contains(&"./gradlew --no-daemon".to_string()));
    }

    #[test]
    fn classifies_oom_exit_137() {
        for text in [
            "Process 'Gradle Test Executor 2' finished with non-zero exit value 137",
            "Worker terminated by SIGKILL",
            "Out of memory: Killed process 4219 (java)",
        ] {
            let matches = classify_failure_signatures(&[("build.log", text)], &proj());
            assert_eq!(matches.len(), 1, "failed on: {text}");
            assert_eq!(matches[0].id, "oom_exit_137");
            assert_eq!(matches[0].category, SignatureCategory::Infra);
            assert!(matches[0]
                .next_commands
                .contains(&"./gradlew --no-daemon --max-workers=2".to_string()));
        }
    }

    #[test]
    fn classifies_jvm_out_of_memory() {
        for text in [
            "java.lang.OutOfMemoryError: Java heap space",
            "java.lang.OutOfMemoryError: Metaspace",
            "java.lang.OutOfMemoryError: GC overhead limit exceeded",
        ] {
            let matches = classify_failure_signatures(&[("task::compileJava", text)], &proj());
            assert_eq!(matches.len(), 1, "failed on: {text}");
            assert_eq!(matches[0].id, "jvm_out_of_memory");
            assert_eq!(matches[0].category, SignatureCategory::Infra);
            assert!(matches[0]
                .next_commands
                .iter()
                .any(|c| c.contains("-Xmx") && c.contains("--max-workers=2")));
        }
    }

    #[test]
    fn classifies_classpath_abi_linkage_and_extracts_symbol() {
        let matches = classify_failure_signatures(
            &[(
                "test:AppTest#run",
                "java.lang.NoSuchMethodError: 'void com.example.Helper.run(java.lang.String)'",
            )],
            &proj(),
        );
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].id, "classpath_abi_linkage");
        assert_eq!(matches[0].category, SignatureCategory::Code);
        assert_eq!(
            matches[0].next_commands[0],
            "rewind audit-classpath --dir /workspace/demo --symbol com.example.Helper.run"
        );

        for text in [
            "java.lang.NoSuchFieldError: INSTANCE",
            "java.lang.ClassNotFoundException: com.example.Missing",
            "java.lang.NoClassDefFoundError: com/example/Missing",
            "java.lang.LinkageError: loader constraint violation",
        ] {
            let res = classify_failure_signatures(&[("task::test", text)], &proj());
            assert_eq!(res.len(), 1, "failed on: {text}");
            assert_eq!(res[0].id, "classpath_abi_linkage");
        }
    }

    #[test]
    fn classifies_test_or_compile_failure_and_deduplicates_deterministically() {
        let texts = [
            ("task::test", "org.opentest4j.AssertionFailedError: expected 1 but was 2"),
            ("test:FooTest#bar", "java.lang.AssertionError: race lost"),
            ("task::compileJava", "Compilation failed; see the compiler error output for details."),
            ("build.log", "Timeout waiting to lock cache"),
            ("build.log2", "Timeout waiting to lock another cache"),
        ];
        let matches = classify_failure_signatures(&texts, &proj());
        assert_eq!(matches.len(), 2);
        // Infra sorts before Code deterministically.
        assert_eq!(matches[0].id, "gradle_lock_timeout");
        assert_eq!(matches[0].category, SignatureCategory::Infra);
        assert_eq!(matches[1].id, "test_or_compile_failure");
        assert_eq!(matches[1].category, SignatureCategory::Code);
        assert_eq!(
            matches[1].next_commands,
            vec!["rewind why-failed --dir /workspace/demo".to_string()]
        );
    }
}
