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
            || line_lower.contains(&format!("status code {code}"))
            || line_lower.contains(&format!("status={code}"))
            || line_lower.contains(&format!("http {code}"))
            || line_lower.contains(&format!("http/1.1 {code}"))
            || line_lower.contains(&format!("http/2 {code}"))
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
            "exit 137",
            "status 137",
            "returncode 137",
            "returned 137",
            "killed (sigkill)",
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
            "direct buffer memory",
            "unable to create native thread",
            "java heap space",
            "metaspace",
            "gc overhead limit exceeded",
        ],
    )
}

fn is_bind_collision(line_lower: &str) -> bool {
    contains_any_ascii_ci(
        line_lower,
        &[
            "bindexception",
            "address already in use",
            "eaddrinuse",
            "port already in use",
            "failed to bind to",
        ],
    ) || ((line_lower.contains("bind") || line_lower.contains("socket"))
        && (line_lower.contains("errno 98") || line_lower.contains("errno 48")))
}

fn is_statistical_assertion(line_lower: &str) -> bool {
    contains_any_ascii_ci(
        line_lower,
        &[
            "p-value",
            "p_value",
            "pvalue",
            "chi-square",
            "chi square",
            "chi_square",
            "chisquare",
            "chi2",
            "ks-test",
            "ks_test",
            "kstest",
            "kolmogorov",
            "monte carlo",
            "monte-carlo",
            "confidence interval",
            "z-score",
            "z_score",
            "significance level",
            "margin of error",
            "statistical",
            "alpha=",
            "rel_tol",
            "abs_tol",
            "within tolerance",
            "exceeded tolerance",
            "outside tolerance",
            "tolerance=",
            "standard deviation",
            "std_dev",
            "stddev",
            "empirical distribution",
            "uniform distribution",
            "normal distribution",
            "gaussian",
            "binomial",
            "quantile",
            "percentile",
            "rng assertion",
        ],
    )
}

/// Returns `true` iff `sig_id` identifies an infrastructure/environment failure signature
/// rather than a product-code or test assertion failure.
pub fn is_environment_failure_signature(sig_id: &str) -> bool {
    matches!(
        sig_id,
        "bind_collision"
            | "network_connection_error"
            | "dependency_resolve_http_error"
            | "oom_exit_137"
            | "jvm_out_of_memory"
            | "gradle_lock_timeout"
            | "gradle_daemon_disappeared"
    )
}

fn match_abi_keyword<'a>(line: &'a str) -> Option<&'static str> {
    const KEYWORDS: [&str; 9] = [
        "UnsupportedClassVersionError",
        "IncompatibleClassChangeError",
        "AbstractMethodError",
        "IllegalAccessError",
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
    let after = after
        .strip_prefix("Could not initialize class ")
        .unwrap_or(after)
        .trim();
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

fn code_diagnostic(line: &str) -> Option<(&'static str, &'static str, &'static str)> {
    let has = |patterns: &[&str]| contains_any_ascii_ci(line, patterns);
    let error = line.starts_with("e: ") || has(&["error", "failed", "exception"]);
    let module_resolution = line
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| word == "resolutionexception");
    Some(
        if has(&[
            "configuration cache problems found",
            "cannot serialize object of type",
        ]) {
            (
                "configuration_cache_error",
                "Configuration cache serialization",
                "Remove non-serializable state from task actions and use Gradle providers.",
            )
        } else if module_resolution
            || has(&[
                "java.lang.module.findexception",
                "inaccessibleobjectexception",
            ])
        {
            (
                "jpms_module_error",
                "Java module access or resolution",
                "Check module paths, requires directives and package visibility.",
            )
        } else if line.contains("stackoverflowerror") {
            (
                "jvm_stack_overflow",
                "JVM stack overflow",
                "Inspect repeated stack frames for unintended recursion.",
            )
        } else if has(&["testtimedoutexception", "timed out after"]) {
            (
                "test_timeout",
                "Test timeout",
                "Check blocked threads and asynchronous test deadlines.",
            )
        } else if has(&[
            "undefined symbols for architecture",
            "undefined reference to",
            "unsatisfiedlinkerror",
        ]) || (has(&["file not found", "no such file or directory"])
            && has(&["#include", "fatal error:", ".h:", ".hpp:"]))
        {
            (
                "native_link_or_compile_error",
                "Native compilation or linkage",
                "Check include paths, linked libraries and JNI architecture.",
            )
        } else if has(&[
            "symbolprocessingexception",
            "kaptbaseerror",
            "[ksp]",
            "[kapt]",
        ]) || (error && has(&["ksp", "kapt"]))
        {
            (
                "annotation_processing_error",
                "KSP or kapt failure",
                "Check processor diagnostics and compatibility with the Kotlin compiler.",
            )
        } else if has(&["unresolved reference", "compilation error. see log"])
            || (error && line.contains(".kt"))
        {
            (
                "kotlin_compilation_error",
                "Kotlin compilation",
                "Check the reported Kotlin source location, imports and compile classpath.",
            )
        } else if has(&["not found: type", "not found: value", "[e006]"])
            || (error && line.contains(".scala"))
        {
            (
                "scala_compilation_error",
                "Scala compilation",
                "Check Scala imports and the compile classpath.",
            )
        } else if line.contains("unable to resolve class") || (error && line.contains(".groovy")) {
            (
                "groovy_compilation_error",
                "Groovy compilation",
                "Check Groovy imports and the compile classpath.",
            )
        } else {
            return None;
        },
    )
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
                format!("rewind build diagnose --dir {proj}"),
            ],
        });
    }

    let repository = contains_any_ascii_ci(
        &lower,
        &[
            "could not resolve",
            "could not get",
            "could not head",
            "repo.maven",
            "jcenter",
            "gradle.org",
            "downloading https://",
        ],
    );
    let socket_timeout = lower.contains("sockettimeoutexception");
    if (!socket_timeout || repository)
        && (contains_http_status_code(&lower)
            // A bare "Could not resolve <coordinate>" is not a network error: Gradle prints it
            // for a coordinate that does not exist too. Require a status, a failed GET/HEAD or a
            // DNS failure.
            || contains_any_ascii_ci(
                &lower,
                &[
                    "could not get 'http",
                    "could not head 'http",
                    "unknownhostexception",
                ],
            )
            || (repository && (socket_timeout || lower.contains("connection timed out"))))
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
                format!("rewind build diagnose --dir {proj}"),
            ],
        });
    }

    if contains_any_ascii_ci(
        &lower,
        &[
            "sockettimeoutexception",
            "connection timed out",
            "connectionrefused",
            "connection refused",
            "econnrefused",
            "connectexception",
            "urlerror",
            "urllib.error.",
            "requests.exceptions.connectionerror",
            "gaierror",
            "nameresolutionerror",
            "temporary failure in name resolution",
            "nodename nor servname",
        ],
    ) {
        return Some(LogSignatureMatch {
            id: "network_connection_error".to_string(),
            category: SignatureCategory::Infra,
            label: "Network / DNS / External-IO Error".to_string(),
            matched_text: truncate_line(line),
            source: source.to_string(),
            remediation: "External network, socket, or DNS resolution failed. Isolate or mock external I/O, or verify upstream service and DNS availability.".to_string(),
            next_commands: vec![format!("rewind build diagnose --dir {proj}")],
        });
    }

    if is_bind_collision(&lower) {
        return Some(LogSignatureMatch {
            id: "bind_collision".to_string(),
            category: SignatureCategory::Infra,
            label: "Port / Socket Bind Collision".to_string(),
            matched_text: truncate_line(line),
            source: source.to_string(),
            remediation: "A socket bind failed because the port or address is already in use (EADDRINUSE / BindException). Use ephemeral port 0, isolate workers, or scan for leaked/hardcoded ports.".to_string(),
            next_commands: {
                // `--detect-port-leaks` needs a target: only offered when the failing test is known.
                let leak_check = source.strip_prefix("test:").map(|target| {
                    if target.contains("::") {
                        format!("rewind check --runtime python --detect-port-leaks --seeds 50 -- {target}")
                    } else {
                        format!("rewind check --runtime jvm --junit --detect-port-leaks --seeds 50 -- {target}")
                    }
                });
                let mut cmds = vec![format!("rewind hunt scan --dir {proj}")];
                cmds.extend(leak_check);
                cmds.push(format!("rewind build diagnose --dir {proj}"));
                cmds
            },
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
                format!("rewind build diagnose --dir {proj}"),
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
                format!("rewind build diagnose --dir {proj}"),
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
            remediation: "Check heap, metaspace, direct memory and native thread limits. Reduce worker parallelism before increasing memory limits.".to_string(),
            next_commands: vec![
                "./gradlew --no-daemon --max-workers=2 -Dorg.gradle.jvmargs=-Xmx2g".to_string(),
                format!("rewind build diagnose --dir {proj}"),
            ],
        });
    }

    // IncompatibleClassChangeError also occurs in ordinary dependency mismatches.
    let app_class_change = lower.contains("incompatibleclasschangeerror")
        && !contains_any_ascii_ci(
            &lower,
            &[
                "rewind",
                "does not implement collection",
                "does not implement java.util.collection",
            ],
        );
    if !app_class_change && crate::schema::looks_like_instrumentation_linkage_corruption(line) {
        return Some(LogSignatureMatch {
            id: "instrumentation_linkage_corruption".to_string(),
            category: SignatureCategory::Infra,
            label: "Bytecode / Instrumentation Linkage Corruption".to_string(),
            matched_text: truncate_line(line),
            source: source.to_string(),
            remediation: "Rewind's bytecode instrumentation caused a JVM linkage or bytecode verification error rather than a product-code failure. Inspect the agent instrumentation log or exclude the affected class.".to_string(),
            next_commands: vec![
                format!("rewind build diagnose --dir {proj}"),
                format!("rewind check --dir {proj}"),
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
                format!("rewind build classpath --dir {proj} --symbol {sym}"),
                format!("rewind build diagnose --dir {proj}"),
            ],
        });
    }

    if contains_any_ascii_ci(
        &lower,
        &[
            "state_leak",
            "state leak",
            "static_mutation",
            "static mutation",
            "order-dependent",
            "order dependent",
            "test-order",
            "test pollution",
            "polluter",
        ],
    ) {
        return Some(LogSignatureMatch {
            id: "order_dependent_state_leak".to_string(),
            category: SignatureCategory::Code,
            label: "Order-Dependent / State-Leak Signal".to_string(),
            matched_text: truncate_line(line),
            source: source.to_string(),
            remediation: "Tests exhibit order-dependent state leakage or shared static mutation. Bisect test order to isolate the polluter and victim.".to_string(),
            next_commands: vec![
                "rewind bisect order".to_string(),
                format!("rewind build diagnose --dir {proj}"),
            ],
        });
    }

    if let Some((id, label, remediation)) = code_diagnostic(&lower) {
        return Some(LogSignatureMatch {
            id: id.to_string(),
            category: SignatureCategory::Code,
            label: label.to_string(),
            matched_text: truncate_line(line),
            source: source.to_string(),
            remediation: remediation.to_string(),
            next_commands: vec![format!("rewind build diagnose --dir {proj}")],
        });
    }

    if is_statistical_assertion(&lower) {
        return Some(LogSignatureMatch {
            id: "statistical_assertion".to_string(),
            category: SignatureCategory::Code,
            label: "Statistical / Stochastic Assertion Failure".to_string(),
            matched_text: truncate_line(line),
            source: source.to_string(),
            remediation: "A stochastic or statistical tolerance assertion failed (e.g., p-value, chi-square, confidence interval, or distribution check). Seed RNG deterministically or widen/adjust statistical bounds and sample size.".to_string(),
            next_commands: vec![
                "rewind check --seed-entropy".to_string(),
                format!("rewind build diagnose --dir {proj}"),
            ],
        });
    }

    if contains_any_ascii_ci(
        &lower,
        &[
            "comparisonfailure",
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
            next_commands: vec![format!("rewind build diagnose --dir {proj}")],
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
            .any(|c| c.contains("rewind build diagnose")));
    }

    #[test]
    fn classifies_dependency_resolve_http_errors() {
        let cases = [
            "Could not GET 'https://repo.example/a.pom'. Received status code 502 from server: Bad Gateway",
            "Received status code 503 from server: Service Unavailable",
            "HTTP 504 Gateway Timeout while fetching dependency",
            "Could not GET repo.maven.apache.org: java.net.SocketTimeoutException: Connection timed out",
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

        // A coordinate that does not exist is not a network failure.
        for text in [
            "Could not resolve com.example:lib:1.2.3.",
            "> Could not resolve all files for configuration ':compileClasspath'.",
            "   > Could not find com.example:does-not-exist:1.2.3.",
        ] {
            let m = classify_failure_signatures(&[("build.log", text)], &proj());
            assert!(
                m.iter().all(|s| s.id != "dependency_resolve_http_error"),
                "misclassified as HTTP error: {text}"
            );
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
            "rewind build classpath --dir /workspace/demo --symbol com.example.Helper.run"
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
            vec!["rewind build diagnose --dir /workspace/demo".to_string()]
        );
    }

    #[test]
    fn classifies_expanded_http_502_503_504_formats() {
        let cases = [
            "HTTP/1.1 502 Bad Gateway",
            "HTTP/1.1 503 Service Unavailable",
            "HTTP/1.1 504 Gateway Timeout",
            "HTTP/2 502 from upstream",
            "HTTP/2 503",
            "HTTP/2 504",
            "upstream failure status=502",
            "proxy error status=503",
            "gateway status=504",
            "server returned status code 502",
            "server returned status code 503",
            "server returned status code 504",
        ];
        for text in cases {
            let matches = classify_failure_signatures(&[("build.log", text)], &proj());
            assert_eq!(matches.len(), 1, "failed on: {text}");
            assert_eq!(matches[0].id, "dependency_resolve_http_error");
            assert_eq!(matches[0].category, SignatureCategory::Infra);
        }

        // Assertion messages containing 502/503/504 must still not trigger HTTP errors.
        for non_http in [
            "expected: <502> but was: <501>",
            "expected: <503> but was: <200>",
            "expected: <504> but was: <404>",
        ] {
            let matches = classify_failure_signatures(&[("test", non_http)], &proj());
            assert!(matches.is_empty(), "false positive on: {non_http}");
        }
    }

    #[test]
    fn classifies_expanded_oom_exit_137_formats() {
        for text in [
            "Command failed with exit 137",
            "Worker terminated with status 137",
            "Subprocess failed with returncode 137",
            "Process was killed (SIGKILL) by supervisor",
        ] {
            let matches = classify_failure_signatures(&[("build.log", text)], &proj());
            assert_eq!(matches.len(), 1, "failed on: {text}");
            assert_eq!(matches[0].id, "oom_exit_137");
            assert_eq!(matches[0].category, SignatureCategory::Infra);
        }
    }

    #[test]
    fn classifies_network_connection_and_dns_errors() {
        let cases = [
            "ConnectionRefusedError: [Errno 111] Connection refused",
            "java.net.ConnectException: Connection refused (Connection refused)",
            "connect ECONNREFUSED 127.0.0.1:8080",
            "urllib.error.URLError: <urlopen error [Errno 61] Connection refused>",
            "requests.exceptions.ConnectionError: HTTPConnectionPool(host='api.local', port=80)",
            "socket.gaierror: [Errno -2] Name or service not known",
            "urllib3.exceptions.NameResolutionError: Failed to resolve 'db.internal'",
            "Temporary failure in name resolution",
            "nodename nor servname provided, or not known",
        ];
        for text in cases {
            let matches = classify_failure_signatures(&[("test.log", text)], &proj());
            assert_eq!(matches.len(), 1, "failed on: {text}");
            assert_eq!(matches[0].id, "network_connection_error");
            assert_eq!(matches[0].category, SignatureCategory::Infra);
            assert_eq!(matches[0].label, "Network / DNS / External-IO Error");
            assert!(matches[0]
                .next_commands
                .iter()
                .any(|c| c.contains("rewind build diagnose")));
        }
    }

    #[test]
    fn classifies_order_dependent_state_leak_signals() {
        let cases = [
            "Detected state_leak across test cases",
            "Mutable state leak in GlobalRegistry",
            "static_mutation detected on Config.INSTANCE",
            "Unexpected static mutation between tests",
            "Failure is order-dependent under shuffled execution",
            "Test exhibits order dependent behavior",
            "Reproduced under test-order seed 42",
            "Suspected test pollution from earlier suite",
            "Identify polluter test before victim test",
        ];
        for text in cases {
            let matches = classify_failure_signatures(&[("test.log", text)], &proj());
            assert_eq!(matches.len(), 1, "failed on: {text}");
            assert_eq!(matches[0].id, "order_dependent_state_leak");
            assert_eq!(matches[0].category, SignatureCategory::Code);
            assert_eq!(matches[0].label, "Order-Dependent / State-Leak Signal");
            assert!(matches[0]
                .next_commands
                .contains(&"rewind bisect order".to_string()));
            assert!(matches[0]
                .next_commands
                .iter()
                .any(|c| c.contains("rewind build diagnose")));
        }

        // Normal assertion/compile failures must not match order_dependent_state_leak.
        for normal in [
            "java.lang.AssertionError: expected true",
            "org.opentest4j.AssertionFailedError: expected: <1> but was: <2>",
            "Compilation failed; see the compiler error output for details.",
        ] {
            let matches = classify_failure_signatures(&[("task::test", normal)], &proj());
            assert_eq!(matches.len(), 1);
            assert_eq!(matches[0].id, "test_or_compile_failure");
        }
    }

    #[test]
    fn classifies_bind_collision_signatures() {
        let cases = [
            "java.net.BindException: Address already in use (Bind failed)",
            "OSError: [Errno 98] Address already in use",
            "socket.bind failed with Errno 48",
            "bind() failed: errno 98",
            "listen EADDRINUSE: address already in use 127.0.0.1:8080",
            "Port already in use: 9000",
            "Failed to bind to 0.0.0.0:8080",
        ];
        for text in cases {
            let matches = classify_failure_signatures(&[("stderr.log", text)], &proj());
            assert_eq!(matches.len(), 1, "failed on: {text}");
            assert_eq!(matches[0].id, "bind_collision");
            assert_eq!(matches[0].category, SignatureCategory::Infra);
            assert!(matches[0]
                .next_commands
                .iter()
                .any(|c| c.contains("rewind hunt scan")));
            // No known failing test: no target-less `rewind check --detect-port-leaks`.
            assert!(!matches[0]
                .next_commands
                .iter()
                .any(|c| c.contains("--detect-port-leaks")));
            assert!(matches[0]
                .next_commands
                .iter()
                .any(|c| c.contains("rewind build diagnose")));
            assert!(is_environment_failure_signature(&matches[0].id));
        }

        // A failing test source gives the port-leak check its target.
        let with_test = classify_failure_signatures(
            &[("test:injtest.PortATest#bindsFixedPort", "java.net.BindException: Address already in use")],
            &proj(),
        );
        assert!(with_test[0].next_commands.iter().any(|c| c
            == "rewind check --runtime jvm --junit --detect-port-leaks --seeds 50 -- injtest.PortATest#bindsFixedPort"));

        // Unrelated socket/bind text without collision indicators must not match.
        let non_bind = classify_failure_signatures(
            &[("test.log", "bound socket successfully on ephemeral port 54321")],
            &proj(),
        );
        assert!(non_bind.is_empty());
    }

    #[test]
    fn classifies_statistical_assertion_before_generic_test_failure() {
        let cases = [
            "AssertionError: p-value 0.002 < 0.01",
            "AssertionFailedError: p_value=0.001 below threshold",
            "pvalue check failed for uniform sample",
            "chi-square test failed: stat=24.1",
            "chi2 goodness-of-fit rejected null hypothesis",
            "ks-test failed (kolmogorov-smirnov statistic too high)",
            "Monte Carlo estimate outside confidence interval",
            "z-score 3.8 exceeded alpha=0.001",
            "within tolerance check failed (rel_tol=1e-3, abs_tol=1e-6)",
            "Empirical distribution diverged from normal distribution (gaussian)",
            "quantile / percentile bound failed for binomial RNG assertion",
            "standard deviation (std_dev) exceeded tolerance",
        ];
        for text in cases {
            let matches = classify_failure_signatures(&[("test.log", text)], &proj());
            assert_eq!(matches.len(), 1, "failed on: {text}");
            assert_eq!(matches[0].id, "statistical_assertion", "text: {text}");
            assert_eq!(matches[0].category, SignatureCategory::Code);
            assert!(!is_environment_failure_signature(&matches[0].id));
        }

        // Standard assertion errors without statistical terms must still match test_or_compile_failure.
        let standard = classify_failure_signatures(
            &[("test.log", "AssertionError: expected 42 but was 41")],
            &proj(),
        );
        assert_eq!(standard.len(), 1);
        assert_eq!(standard[0].id, "test_or_compile_failure");
    }

    #[test]
    fn environment_failure_signature_predicate_matches_exact_set() {
        for env_sig in [
            "bind_collision",
            "network_connection_error",
            "dependency_resolve_http_error",
            "oom_exit_137",
            "jvm_out_of_memory",
            "gradle_lock_timeout",
            "gradle_daemon_disappeared",
        ] {
            assert!(is_environment_failure_signature(env_sig), "{env_sig}");
        }
        for non_env in [
            "statistical_assertion",
            "test_or_compile_failure",
            "order_dependent_state_leak",
            "classpath_abi_linkage",
            "instrumentation_linkage_corruption",
            "unknown",
        ] {
            assert!(!is_environment_failure_signature(non_env), "{non_env}");
        }
    }

    #[test]
    fn classifies_instrumentation_linkage_corruption_before_abi_linkage() {
        let cases = [
            "java.lang.IncompatibleClassChangeError: class Foo does not implement java.util.Collection",
            "java.lang.VerifyError: Bad type on operand stack",
            "java.lang.ClassFormatError: Illegal method name",
            "java.lang.ClassCircularityError: dev/rewind/agent/Foo",
            "java.lang.IllegalAccessError: illegal lookupClass: class com.example.Foo",
            "java.lang.NoSuchMethodError: 'void dev.rewind.agent.RewindRuntime.hook()'",
            "java.lang.NoClassDefFoundError: dev/rewind/agent/RewindRuntime",
            "java.lang.AbstractMethodError: Receiver class com.example.MyExec does not define RewindRunnable",
        ];
        for text in cases {
            let matches = classify_failure_signatures(&[("stderr.log", text)], &proj());
            assert_eq!(matches.len(), 1, "failed on: {text}");
            assert_eq!(matches[0].id, "instrumentation_linkage_corruption");
            assert_eq!(matches[0].category, SignatureCategory::Infra);
            assert_eq!(
                matches[0].label,
                "Bytecode / Instrumentation Linkage Corruption"
            );
            assert!(!is_environment_failure_signature(&matches[0].id));
        }

        // Regular app-level ABI error without dev.rewind.* must still match classpath_abi_linkage.
        let app_abi = classify_failure_signatures(
            &[(
                "test.log",
                "java.lang.NoSuchMethodError: 'void com.example.Helper.run()'",
            )],
            &proj(),
        );
        assert_eq!(app_abi.len(), 1);
        assert_eq!(app_abi[0].id, "classpath_abi_linkage");
    }

    #[test]
    fn recognizes_compiler_runtime_and_test_diagnostics() {
        for (id, cases) in [
            (
                "kotlin_compilation_error",
                &[
                    "Unresolved reference: A",
                    "Compilation error. See log",
                    "e: file:///Foo.kt:3:2 missing",
                ][..],
            ),
            (
                "scala_compilation_error",
                &[
                    "not found: type X",
                    "not found: value x",
                    "[E006]",
                    "[error] Foo.scala:4",
                ],
            ),
            (
                "annotation_processing_error",
                &[
                    "SymbolProcessingException",
                    "KaptBaseError",
                    "e: [ksp] missing",
                    "kapt failed",
                ],
            ),
            (
                "groovy_compilation_error",
                &["unable to resolve class X", "Foo.groovy: error"],
            ),
            (
                "native_link_or_compile_error",
                &[
                    "#include <foo.h> file not found",
                    "fatal error: 'jni.h' file not found",
                    "Undefined symbols for architecture",
                    "undefined reference to x",
                    "UnsatisfiedLinkError",
                ],
            ),
            (
                "classpath_abi_linkage",
                &[
                    "UnsupportedClassVersionError",
                    "IncompatibleClassChangeError",
                    "AbstractMethodError",
                    "IllegalAccessError",
                ],
            ),
            (
                "jpms_module_error",
                &[
                    "java.lang.module.FindException",
                    "ResolutionException",
                    "InaccessibleObjectException",
                ],
            ),
            (
                "jvm_out_of_memory",
                &[
                    "OutOfMemoryError",
                    "Direct buffer memory",
                    "unable to create native thread",
                    "Java heap space",
                    "Metaspace",
                ],
            ),
            ("jvm_stack_overflow", &["StackOverflowError"]),
            (
                "configuration_cache_error",
                &[
                    "Configuration cache problems found",
                    "cannot serialize object of type X",
                ],
            ),
            ("test_or_compile_failure", &["org.junit.ComparisonFailure"]),
            (
                "test_timeout",
                &["TestTimedOutException", "test timed out after 500 ms"],
            ),
        ] {
            for line in cases {
                assert_eq!(classify_line(line, "log", ".").unwrap().id, id, "{line}");
            }
        }
        assert!(classify_line("> Task :kspKotlin UP-TO-DATE", "log", ".").is_none());
        assert_eq!(
            extract_abi_symbol(
                "NoClassDefFoundError: Could not initialize class com.example.Foo",
                "NoClassDefFoundError"
            )
            .as_deref(),
            Some("com.example.Foo")
        );
        assert_eq!(
            classify_line(
                "java.net.SocketTimeoutException: Connection timed out",
                ":test",
                "."
            )
            .unwrap()
            .id,
            "network_connection_error"
        );
    }
}
