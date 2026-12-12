//! Syscall-trace (`strace` / `dtruss` / `fs_usage`) blind-spot audit against `InputManifest`.

use crate::manifest::InputManifest;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use walkdir::{DirEntry, WalkDir};

/// Classification for a file discrepancy between OS syscall opens and an `InputManifest`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlindSpotCategory {
    WorkspaceFile,
    ConfigFile,
    TempFile,
    ExternalFile,
    RuntimeLibrary,
    ManifestOnly,
}

/// Single blind-spot discrepancy entry.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlindSpotEntry {
    pub path: String,
    pub category: BlindSpotCategory,
    pub reason: String,
}

/// Availability and metrics for OS-level syscall tracing (`strace` / `dtruss`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum OsSyscallCoverage {
    Available {
        #[serde(rename = "coveragePct")]
        coverage_pct: f64,
        #[serde(rename = "matchedCount")]
        matched_count: usize,
        #[serde(rename = "filteredOsOpens")]
        filtered_os_opens: usize,
        #[serde(rename = "totalOsOpens")]
        total_os_opens: usize,
    },
    Unavailable {
        reason: String,
    },
}

/// A single observed or statically discovered JVM/JNI native boundary.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JniBoundaryObservation {
    pub kind: String,
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Java/JNI-boundary fallback coverage when OS-level syscall tracing is unavailable.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JavaJniCoverage {
    pub available: bool,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage_pct: Option<f64>,
    pub observed_native_libraries: Vec<String>,
    pub observed_native_calls: Vec<JniBoundaryObservation>,
    pub matched_manifest_entries: usize,
    pub total_observed_boundaries: usize,
    pub caveat: String,
}

/// Summary report comparing OS-level opened files against a recorded `InputManifest`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlindSpotReport {
    pub total_os_opens: usize,
    pub filtered_os_opens: usize,
    pub manifest_files_count: usize,
    pub matched_count: usize,
    pub unobserved_native_opens: Vec<BlindSpotEntry>,
    pub manifest_only: Vec<String>,
    pub coverage_pct: f64,
    pub tracer_available: bool,
    pub tracer_note: Option<String>,
    pub os_syscall_coverage: OsSyscallCoverage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub java_jni_coverage: Option<JavaJniCoverage>,
}

impl BlindSpotReport {
    /// Format both OS syscall coverage and optional Java/JNI boundary coverage for human output.
    pub fn format_human_summary(&self) -> String {
        let mut lines = Vec::new();
        match &self.os_syscall_coverage {
            OsSyscallCoverage::Available {
                coverage_pct,
                matched_count,
                filtered_os_opens,
                total_os_opens,
            } => {
                lines.push(format!(
                    "os_syscall_coverage: Available ({coverage_pct:.1}%, matched={matched_count}/{filtered_os_opens} filtered_os_opens, total_os_opens={total_os_opens})"
                ));
            }
            OsSyscallCoverage::Unavailable { reason } => {
                lines.push(format!("os_syscall_coverage: Unavailable ({reason})"));
            }
        }

        if let Some(jni) = &self.java_jni_coverage {
            let pct_str = jni
                .coverage_pct
                .map(|p| format!("{p:.1}%"))
                .unwrap_or_else(|| "n/a".to_string());
            lines.push(format!(
                "java_jni_coverage: {pct_str} (source={}, native_libraries={}, native_calls={}, matched={}/{})",
                jni.source,
                jni.observed_native_libraries.len(),
                jni.observed_native_calls.len(),
                jni.matched_manifest_entries,
                jni.total_observed_boundaries,
            ));
            lines.push(format!("caveat: {}", jni.caveat));
        }

        lines.join("\n")
    }
}

/// Output of attempting to run an OS syscall tracer (`dtruss` on macOS, `strace` on Linux).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SyscallTraceOutput {
    pub tracer_available: bool,
    pub exit_code: Option<i32>,
    pub os_opens: Vec<String>,
    pub note: Option<String>,
}

fn extract_first_quoted(s: &str) -> Option<String> {
    let start = s.find('"')?;
    let rest = &s[start + 1..];
    let end = rest.find('"')?;
    let raw = &rest[..end];
    let cleaned = raw.trim_end_matches("\\0").trim_end_matches('\0');
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned.to_string())
    }
}

fn line_indicates_failed_syscall(line: &str) -> bool {
    if let Some(eq_idx) = line.rfind("= ") {
        let after = line[eq_idx + 2..].trim_start();
        return after.starts_with("-1");
    }
    false
}

/// Parse opened file paths from `strace`, `dtruss`, `fs_usage`, a JSON string array, or newline-delimited paths.
pub fn parse_syscall_trace(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    if trimmed.starts_with('[') {
        if let Ok(arr) = serde_json::from_str::<Vec<String>>(trimmed) {
            let unique: BTreeSet<String> = arr
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            return unique.into_iter().collect();
        }
    }

    let mut opens = BTreeSet::new();
    for raw_line in trimmed.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        // strace / dtruss syscall formats: open(...), openat(...), openat2(...), open_nocancel(...)
        if line.contains("open") && line.contains('(') && line.contains('"') {
            if line_indicates_failed_syscall(line) {
                continue;
            }
            if let Some(path) = extract_first_quoted(line) {
                opens.insert(path);
            }
            continue;
        }

        // macOS `fs_usage` lines: `<timestamp>  open  F=3  (R_____)  /path/to/file  ...`
        if line.contains(" open") || line.contains("\topen") {
            let tokens: Vec<&str> = line.split_whitespace().collect();
            if let Some(path_tok) = tokens.iter().find(|t| t.starts_with('/')) {
                opens.insert((*path_tok).to_string());
                continue;
            }
        }

        // Plain newline-separated path fallback (ignore diagnostic/strace summary lines).
        if !line.contains('(')
            && !line.starts_with("---")
            && !line.starts_with("+++")
            && (line.starts_with('/') || line.starts_with("./") || line.contains('/'))
        {
            opens.insert(line.to_string());
        }
    }

    opens.into_iter().collect()
}

fn normalize_path_str(raw: &str, project_root: Option<&str>) -> String {
    let unified = raw.trim().replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    let is_abs = unified.starts_with('/');

    for comp in Path::new(&unified).components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !parts.is_empty() && parts.last() != Some(&"..") {
                    parts.pop();
                } else if !is_abs {
                    parts.push("..");
                }
            }
            Component::Normal(seg) => {
                if let Some(s) = seg.to_str() {
                    parts.push(s);
                }
            }
            Component::RootDir | Component::Prefix(_) => {}
        }
    }

    let mut norm = if is_abs {
        format!("/{}", parts.join("/"))
    } else {
        parts.join("/")
    };

    if let Some(root) = project_root {
        let norm_root = root.trim_end_matches('/');
        if !norm_root.is_empty() {
            if let Some(stripped) = norm.strip_prefix(norm_root) {
                if let Some(rel) = stripped.strip_prefix('/') {
                    if !rel.is_empty() {
                        norm = rel.to_string();
                    }
                }
            }
        }
    }

    norm
}

fn is_standard_runtime_or_os_open(norm_path: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "/dev/",
        "/proc/",
        "/sys/",
        "/etc/ld.so",
        "/etc/localtime",
        "/etc/nsswitch.conf",
        "/etc/resolv.conf",
        "/etc/hosts",
        "/etc/ssl/",
        "/usr/lib/",
        "/usr/share/",
        "/lib/",
        "/lib64/",
        "/System/Library/",
        "/Library/Apple/",
        "/Library/Frameworks/Python.framework/",
        "/usr/dyld",
        "/private/var/db/dyld",
    ];
    if PREFIXES.iter().any(|p| norm_path.starts_with(p)) {
        return true;
    }

    const SUBSTRS: &[&str] = &[
        "/jre/lib/",
        "/jdk/lib/",
        "/jmods/",
        "/__pycache__/",
        "/site-packages/",
        "/dist-packages/",
        "/lib/python3.",
        "/.gradle/caches/",
        "/.m2/repository/",
    ];
    if SUBSTRS.iter().any(|s| norm_path.contains(s)) {
        return true;
    }

    norm_path.ends_with(".pyc")
        || norm_path.ends_with(".jmod")
        || (norm_path.starts_with("/opt/homebrew/") && (norm_path.contains("/lib/") || norm_path.ends_with(".dylib")))
}

fn classify_unobserved_open(norm_path: &str) -> (BlindSpotCategory, &'static str) {
    if is_standard_runtime_or_os_open(norm_path) {
        return (
            BlindSpotCategory::RuntimeLibrary,
            "Standard OS or runtime library/cache open",
        );
    }
    if norm_path.starts_with("/tmp/")
        || norm_path.starts_with("/var/tmp/")
        || norm_path.starts_with("/private/tmp/")
    {
        return (
            BlindSpotCategory::TempFile,
            "Temporary directory file opened outside recorded manifest",
        );
    }
    if !norm_path.starts_with('/') {
        if norm_path.ends_with(".properties")
            || norm_path.ends_with(".yaml")
            || norm_path.ends_with(".yml")
            || norm_path.ends_with(".toml")
            || norm_path.ends_with(".json")
            || norm_path.ends_with(".ini")
            || norm_path.ends_with(".conf")
            || norm_path.ends_with(".env")
        {
            return (
                BlindSpotCategory::ConfigFile,
                "Workspace config file opened without manifest tracking",
            );
        }
        return (
            BlindSpotCategory::WorkspaceFile,
            "Workspace file opened without manifest tracking",
        );
    }
    (
        BlindSpotCategory::ExternalFile,
        "Absolute external path opened without manifest tracking",
    )
}

/// Compare OS-level opened file paths against `manifest.files_read`.
pub fn compare_manifest_against_os_opens(
    manifest: &InputManifest,
    os_opens: &[String],
    project_root: Option<&Path>,
    include_runtime_libs: bool,
) -> BlindSpotReport {
    let norm_root = project_root.map(|p| normalize_path_str(&p.to_string_lossy(), None));
    let root_ref = norm_root.as_deref();

    let manifest_norm: BTreeSet<String> = manifest
        .files_read
        .keys()
        .map(|k| normalize_path_str(k, root_ref))
        .filter(|k| !k.is_empty())
        .collect();

    let os_norm_all: BTreeSet<String> = os_opens
        .iter()
        .map(|p| normalize_path_str(p, root_ref))
        .filter(|p| !p.is_empty())
        .collect();

    let total_os_opens = os_norm_all.len();
    let filtered_os: BTreeSet<String> = os_norm_all
        .into_iter()
        .filter(|p| include_runtime_libs || !is_standard_runtime_or_os_open(p))
        .collect();
    let filtered_os_opens = filtered_os.len();

    let mut matched_count = 0usize;
    let mut unobserved_native_opens = Vec::new();

    for path in &filtered_os {
        if manifest_norm.contains(path) {
            matched_count += 1;
        } else {
            let (category, reason) = classify_unobserved_open(path);
            unobserved_native_opens.push(BlindSpotEntry {
                path: path.clone(),
                category,
                reason: reason.to_string(),
            });
        }
    }

    let manifest_only: Vec<String> = manifest_norm
        .iter()
        .filter(|p| !filtered_os.contains(*p))
        .cloned()
        .collect();

    let coverage_pct = if filtered_os_opens == 0 {
        100.0
    } else {
        ((matched_count as f64 / filtered_os_opens as f64) * 1000.0).round() / 10.0
    };

    BlindSpotReport {
        total_os_opens,
        filtered_os_opens,
        manifest_files_count: manifest_norm.len(),
        matched_count,
        unobserved_native_opens,
        manifest_only,
        coverage_pct,
        tracer_available: true,
        tracer_note: None,
        os_syscall_coverage: OsSyscallCoverage::Available {
            coverage_pct,
            matched_count,
            filtered_os_opens,
            total_os_opens,
        },
        java_jni_coverage: None,
    }
}

/// Parse `csrutil status` output on macOS.
///
/// Returns `Some(true)` if SIP blocks DTrace (e.g. `"System Integrity Protection status: enabled"`
/// or a custom configuration containing `"DTrace: disabled"`), `Some(false)` if SIP is disabled
/// (`"System Integrity Protection status: disabled"`), and `None` otherwise.
pub fn parse_csrutil_status(output: &str) -> Option<bool> {
    let lower = output.to_ascii_lowercase();
    if lower.contains("dtrace: disabled") {
        return Some(true);
    }
    if lower.contains("system integrity protection status: enabled") {
        return Some(true);
    }
    if lower.contains("system integrity protection status: disabled") {
        return Some(false);
    }
    None
}

/// Detect whether macOS System Integrity Protection (SIP) blocks DTrace/dtruss.
///
/// Returns `false` on non-macOS platforms.
pub fn detect_macos_sip_blocks_dtrace() -> bool {
    if !cfg!(target_os = "macos") {
        return false;
    }
    let Ok(output) = Command::new("csrutil").arg("status").output() else {
        return false;
    };
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    parse_csrutil_status(&combined).unwrap_or(false)
}

/// Return `true` if syscall tracer stderr indicates macOS SIP or missing ptrace/DTrace privileges.
pub fn is_dtrace_sip_or_privilege_error(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("dtrace: failed to initialize dtrace: dtrace requires additional privileges")
        || lower.contains("requires additional privileges")
        || lower.contains("system integrity protection")
        || lower.contains("operation not permitted")
        || lower.contains("ptrace")
}

/// Attempt to run `strace` (Linux) or `dtruss` (macOS) around `program args`,
/// falling back gracefully if the tracer binary is missing, blocked by macOS SIP, or lacks privileges.
pub fn run_syscall_trace_command(
    program: &str,
    args: &[String],
    cwd: Option<&Path>,
    env: &[(String, String)],
) -> Result<SyscallTraceOutput> {
    if cfg!(target_os = "macos") && detect_macos_sip_blocks_dtrace() {
        return Ok(SyscallTraceOutput {
            tracer_available: false,
            exit_code: None,
            os_opens: Vec::new(),
            note: Some("macOS SIP blocks dtrace".to_string()),
        });
    }

    let mut cmd = if cfg!(target_os = "macos") {
        let mut c = Command::new("dtruss");
        c.arg("-f").arg(program).args(args);
        c
    } else {
        let mut c = Command::new("strace");
        c.arg("-f")
            .arg("-e")
            .arg("trace=open,openat,openat2")
            .arg(program)
            .args(args);
        c
    };

    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }

    let output = match cmd.output() {
        Ok(out) => out,
        Err(err) => {
            return Ok(SyscallTraceOutput {
                tracer_available: false,
                exit_code: None,
                os_opens: Vec::new(),
                note: Some(format!("syscall tracer unavailable: {err}")),
            });
        }
    };

    let stderr = String::from_utf8_lossy(&output.stderr);
    if is_dtrace_sip_or_privilege_error(&stderr) && !output.status.success() {
        let first_line = stderr.lines().next().unwrap_or("permission denied").trim();
        let note = if cfg!(target_os = "macos") {
            format!("macOS SIP blocks dtrace: {first_line}")
        } else {
            format!("syscall tracer lacked privileges: {first_line}")
        };
        return Ok(SyscallTraceOutput {
            tracer_available: false,
            exit_code: output.status.code(),
            os_opens: Vec::new(),
            note: Some(note),
        });
    }

    let os_opens = parse_syscall_trace(&stderr);
    Ok(SyscallTraceOutput {
        tracer_available: true,
        exit_code: output.status.code(),
        os_opens,
        note: None,
    })
}

fn non_empty_str_field(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|k| {
        obj.get(*k)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
    })
}

fn parse_jni_observation_value(val: &Value, default_kind: &str) -> Option<JniBoundaryObservation> {
    match val {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(JniBoundaryObservation {
                    kind: default_kind.to_string(),
                    target: trimmed.to_string(),
                    caller: None,
                    source: None,
                })
            }
        }
        Value::Object(obj) => {
            let explicit_target = non_empty_str_field(
                obj,
                &["target", "path", "library", "libraryName", "file"],
            );
            let cls = non_empty_str_field(obj, &["className", "class", "owner"]);
            let meth = non_empty_str_field(obj, &["method", "methodName"]);
            let target = explicit_target.or_else(|| match (cls, meth.as_ref()) {
                (Some(c), Some(m)) => Some(format!("{c}.{m}")),
                (None, Some(m)) => Some(m.clone()),
                (Some(c), None) => Some(c),
                (None, None) => None,
            })?;

            let kind =
                non_empty_str_field(obj, &["kind", "type", "event", "category"]).unwrap_or_else(
                    || {
                        if obj.contains_key("library")
                            || obj.contains_key("libraryName")
                            || obj.contains_key("path")
                            || obj.contains_key("file")
                        {
                            "native_library".to_string()
                        } else if meth.is_some() {
                            "native_method".to_string()
                        } else {
                            default_kind.to_string()
                        }
                    },
                );

            let caller =
                non_empty_str_field(obj, &["caller", "callerClass", "stackTop", "thread", "loc"]);
            let source = non_empty_str_field(obj, &["source"]);

            Some(JniBoundaryObservation {
                kind,
                target,
                caller,
                source,
            })
        }
        _ => None,
    }
}

/// Parse `jni-observations.json` produced by `RewindJniObserver` or compatible JSON arrays/objects.
pub fn parse_jni_observations_json(raw: &str) -> Result<Vec<JniBoundaryObservation>> {
    let val: Value =
        serde_json::from_str(raw).context("failed to parse JNI observations JSON")?;
    let mut out = BTreeSet::new();

    match &val {
        Value::Array(items) => {
            for item in items {
                if let Some(obs) = parse_jni_observation_value(item, "jni_boundary") {
                    out.insert(obs);
                }
            }
        }
        Value::Object(obj) => {
            let mut matched_wrapper_key = false;
            for (key, default_kind) in [
                ("observations", "jni_boundary"),
                ("events", "jni_boundary"),
                ("libraries", "native_library"),
                ("nativeLibraries", "native_library"),
                ("loadedLibraries", "native_library"),
                ("nativeMethods", "native_method"),
                ("declaredNativeMethods", "native_method"),
                ("nativeCalls", "jni_boundary"),
            ] {
                if let Some(arr) = obj.get(key).and_then(|v| v.as_array()) {
                    matched_wrapper_key = true;
                    for item in arr {
                        if let Some(obs) = parse_jni_observation_value(item, default_kind) {
                            out.insert(obs);
                        }
                    }
                }
            }
            if !matched_wrapper_key {
                if let Some(obs) = parse_jni_observation_value(&val, "jni_boundary") {
                    out.insert(obs);
                }
            }
        }
        _ => {}
    }

    Ok(out.into_iter().collect())
}

/// Inject `-Drewind.jniObserve=true` and `-Drewind.jniObserveOut=<out_path>` into JVM command arguments.
///
/// Returns `None` if `program` / `args` does not look like a JVM invocation.
pub fn inject_jni_observe_jvm_args(
    program: &str,
    args: &[String],
    out_path: &Path,
) -> Option<Vec<String>> {
    let program_name = program.rsplit(['/', '\\']).next().unwrap_or(program);
    let is_jvm_program =
        program_name == "java" || program_name.eq_ignore_ascii_case("java.exe");
    let has_jvm_args = args.iter().any(|a| {
        a.starts_with("-javaagent:")
            || a == "-cp"
            || a == "-classpath"
            || a == "--class-path"
            || a.starts_with("-cp=")
            || a.starts_with("--class-path=")
    });

    if !is_jvm_program && !has_jvm_args {
        return None;
    }

    let has_observe = args
        .iter()
        .any(|a| a == "-Drewind.jniObserve" || a.starts_with("-Drewind.jniObserve="));
    let has_out = args
        .iter()
        .any(|a| a.starts_with("-Drewind.jniObserveOut="));

    if has_observe && has_out {
        return Some(args.to_vec());
    }

    let mut insert_idx = None;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if matches!(
            arg.as_str(),
            "-cp"
                | "-classpath"
                | "--class-path"
                | "-p"
                | "--module-path"
                | "--upgrade-module-path"
                | "--add-modules"
                | "--limit-modules"
                | "--add-reads"
                | "--add-exports"
                | "--add-opens"
                | "--patch-module"
        ) {
            i += 2;
            continue;
        }
        if arg == "-jar" || arg == "-m" || arg == "--module" || !arg.starts_with('-') {
            insert_idx = Some(i);
            break;
        }
        i += 1;
    }

    let idx = insert_idx.unwrap_or(0);
    let mut updated = Vec::with_capacity(args.len() + 2);
    updated.extend_from_slice(&args[..idx]);
    if !has_observe {
        updated.push("-Drewind.jniObserve=true".to_string());
    }
    if !has_out {
        updated.push(format!("-Drewind.jniObserveOut={}", out_path.display()));
    }
    updated.extend_from_slice(&args[idx..]);
    Some(updated)
}

fn is_skipped_fallback_dir(entry: &DirEntry) -> bool {
    if entry.depth() == 0 || !entry.file_type().is_dir() {
        return false;
    }
    let name = entry.file_name().to_string_lossy();
    matches!(
        name.as_ref(),
        ".git"
            | ".gradle"
            | ".idea"
            | ".mvn"
            | ".rewind"
            | ".rewind-rt"
            | "node_modules"
            | "__pycache__"
            | "target"
            | "build"
    )
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

fn extract_call_target(line: &str, marker: &str) -> String {
    if let Some(idx) = line.find(marker) {
        let after = &line[idx + marker.len()..];
        let arg_slice = after.split(')').next().unwrap_or(after).trim();
        if let Some(quoted) = extract_first_quoted(arg_slice) {
            return quoted;
        }
        if !arg_slice.is_empty() {
            return arg_slice.to_string();
        }
    }
    marker.trim_end_matches('(').to_string()
}

fn has_keyword_token(text: &str, keyword: &str) -> bool {
    let bytes = text.as_bytes();
    let kbytes = keyword.as_bytes();
    let mut start = 0;
    while let Some(pos) = text[start..].find(keyword) {
        let abs = start + pos;
        let before_ok = abs == 0 || {
            let b = bytes[abs - 1];
            !(b.is_ascii_alphanumeric() || b == b'_')
        };
        let after = abs + kbytes.len();
        let after_ok = after < bytes.len() && bytes[after].is_ascii_whitespace();
        if before_ok && after_ok {
            return true;
        }
        start = abs + kbytes.len();
    }
    false
}

fn scan_jvm_source_file(path: &Path, out: &mut BTreeSet<JniBoundaryObservation>) {
    let Ok(content) = fs::read_to_string(path) else {
        return;
    };
    let caller = path.display().to_string();
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let mut in_block_comment = false;

    for raw_line in content.lines() {
        let mut line = raw_line.trim();
        if in_block_comment {
            if let Some(end) = line.find("*/") {
                line = line[end + 2..].trim();
                in_block_comment = false;
            } else {
                continue;
            }
        }
        if let Some(start) = line.find("/*") {
            if let Some(end) = line[start + 2..].find("*/") {
                let after = &line[start + 2 + end + 2..];
                if line[..start].trim().is_empty() {
                    line = after.trim();
                }
            } else {
                line = line[..start].trim();
                in_block_comment = true;
            }
        }
        if line.is_empty() || line.starts_with("//") {
            continue;
        }
        let code = line.split("//").next().unwrap_or(line).trim();
        if code.is_empty() {
            continue;
        }

        for marker in [
            "System.loadLibrary(",
            "System.load(",
            "Runtime.getRuntime().loadLibrary(",
            "Runtime.getRuntime().load(",
        ] {
            if code.contains(marker) {
                let target = extract_call_target(code, marker);
                out.insert(JniBoundaryObservation {
                    kind: "native_library".to_string(),
                    target,
                    caller: Some(caller.clone()),
                    source: Some("static_scan".to_string()),
                });
            }
        }

        if code.contains("NativeLibrary") {
            let target = extract_first_quoted(code).unwrap_or_else(|| "NativeLibrary".to_string());
            out.insert(JniBoundaryObservation {
                kind: "native_library".to_string(),
                target,
                caller: Some(caller.clone()),
                source: Some("static_scan".to_string()),
            });
        }

        if let Some(paren_idx) = code.find('(') {
            let before_paren = &code[..paren_idx];
            if has_keyword_token(before_paren, "native") && !before_paren.contains('"') {
                if let Some(method_name) = before_paren.split_whitespace().last() {
                    let clean_name = method_name.trim_matches(|c: char| !c.is_alphanumeric() && c != '_');
                    if !clean_name.is_empty() {
                        let target = if stem.is_empty() {
                            clean_name.to_string()
                        } else {
                            format!("{stem}.{clean_name}")
                        };
                        out.insert(JniBoundaryObservation {
                            kind: "native_method".to_string(),
                            target,
                            caller: Some(caller.clone()),
                            source: Some("static_scan".to_string()),
                        });
                    }
                }
            }
        }
    }
}

fn scan_jvm_class_file(path: &Path, out: &mut BTreeSet<JniBoundaryObservation>) {
    let Ok(bytes) = fs::read(path) else {
        return;
    };
    let caller = path.display().to_string();
    let has_load_library = contains_bytes(&bytes, b"loadLibrary");
    let has_native_library = contains_bytes(&bytes, b"NativeLibrary");
    let has_system_load = contains_bytes(&bytes, b"java/lang/System")
        && (has_load_library
            || contains_bytes(&bytes, b"\x01\x00\x04load")
            || contains_bytes(&bytes, b"(Ljava/lang/String;)V"));

    if has_load_library {
        out.insert(JniBoundaryObservation {
            kind: "native_library".to_string(),
            target: "loadLibrary".to_string(),
            caller: Some(caller.clone()),
            source: Some("bytecode_scan".to_string()),
        });
    }
    if has_native_library {
        out.insert(JniBoundaryObservation {
            kind: "native_library".to_string(),
            target: "NativeLibrary".to_string(),
            caller: Some(caller.clone()),
            source: Some("bytecode_scan".to_string()),
        });
    }
    if has_system_load {
        out.insert(JniBoundaryObservation {
            kind: "native_library".to_string(),
            target: "java/lang/System".to_string(),
            caller: Some(caller),
            source: Some("bytecode_scan".to_string()),
        });
    }
}

/// Static/bytecode fallback scanning `.java`, `.kt`, and `.class` files for JNI/native boundaries.
pub fn scan_jvm_native_boundaries_fallback(search_roots: &[PathBuf]) -> Vec<JniBoundaryObservation> {
    const MAX_FILES: usize = 2_000;
    const MAX_FILE_BYTES: u64 = 1024 * 1024;
    const MAX_DEPTH: usize = 12;

    let mut out = BTreeSet::new();
    let mut files_scanned = 0usize;

    for root in search_roots {
        if !root.exists() {
            continue;
        }
        let walker = WalkDir::new(root)
            .max_depth(MAX_DEPTH)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| !is_skipped_fallback_dir(e));

        for entry in walker.flatten() {
            if !entry.file_type().is_file() {
                continue;
            }
            if files_scanned >= MAX_FILES {
                return out.into_iter().collect();
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.len() > MAX_FILE_BYTES {
                continue;
            }

            let path = entry.path();
            let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
                continue;
            };
            match ext.to_ascii_lowercase().as_str() {
                "java" | "kt" => {
                    files_scanned += 1;
                    scan_jvm_source_file(path, &mut out);
                }
                "class" => {
                    files_scanned += 1;
                    scan_jvm_class_file(path, &mut out);
                }
                _ => {}
            }
        }
    }

    out.into_iter().collect()
}

fn is_library_observation(obs: &JniBoundaryObservation) -> bool {
    let lower = obs.kind.to_ascii_lowercase();
    lower.contains("lib") || lower.contains("load")
}

fn observation_matches_manifest(
    target: &str,
    root_ref: Option<&str>,
    manifest_norm: &BTreeSet<String>,
) -> bool {
    let norm = normalize_path_str(target, root_ref);
    if !norm.is_empty() && manifest_norm.contains(&norm) {
        return true;
    }

    if !target.contains('/') && !target.contains('\\') {
        let bare = target.trim();
        if bare.is_empty() {
            return false;
        }
        let candidates = [
            format!("lib{bare}.dylib"),
            format!("lib{bare}.so"),
            format!("{bare}.dll"),
            format!("lib{bare}.jnilib"),
            bare.to_string(),
        ];
        return manifest_norm.iter().any(|m| {
            let fname = Path::new(m)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(m.as_str());
            candidates.iter().any(|cand| cand == fname)
        });
    }

    false
}

/// Build a [`JavaJniCoverage`] summary from observed/scanned JNI boundaries and `manifest.files_read`.
pub fn build_java_jni_coverage(
    manifest: &InputManifest,
    observations: &[JniBoundaryObservation],
    source: &str,
    project_root: Option<&Path>,
) -> JavaJniCoverage {
    let norm_root = project_root.map(|p| normalize_path_str(&p.to_string_lossy(), None));
    let root_ref = norm_root.as_deref();

    let manifest_norm: BTreeSet<String> = manifest
        .files_read
        .keys()
        .map(|k| normalize_path_str(k, root_ref))
        .filter(|k| !k.is_empty())
        .collect();

    let mut libs = BTreeSet::new();
    let mut calls = BTreeSet::new();

    for obs in observations {
        if obs.target.trim().is_empty() {
            continue;
        }
        if is_library_observation(obs) {
            libs.insert(obs.target.trim().to_string());
        } else {
            calls.insert(obs.clone());
        }
    }

    let matched_libs = libs
        .iter()
        .filter(|lib| observation_matches_manifest(lib, root_ref, &manifest_norm))
        .count();
    let matched_calls = calls
        .iter()
        .filter(|call| observation_matches_manifest(&call.target, root_ref, &manifest_norm))
        .count();

    let observed_native_libraries: Vec<String> = libs.into_iter().collect();
    let observed_native_calls: Vec<JniBoundaryObservation> = calls.into_iter().collect();
    let matched_manifest_entries = matched_libs + matched_calls;
    let total_observed_boundaries =
        observed_native_libraries.len() + observed_native_calls.len();

    let coverage_pct = if total_observed_boundaries == 0 {
        None
    } else {
        Some(
            ((matched_manifest_entries as f64 / total_observed_boundaries as f64) * 1000.0).round()
                / 10.0,
        )
    };

    JavaJniCoverage {
        available: !observations.is_empty() || source == "jni_observer",
        source: source.to_string(),
        coverage_pct,
        observed_native_libraries,
        observed_native_calls,
        matched_manifest_entries,
        total_observed_boundaries,
        caveat: "Kernel-level syscalls outside the JVM/JNI boundary were not traced because OS syscall tracing is unavailable.".to_string(),
    }
}

fn extract_classpath_roots(args: &[String], project_root: Option<&Path>) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut seen = BTreeSet::new();

    let mut push_unique = |p: PathBuf| {
        if seen.insert(p.clone()) {
            roots.push(p);
        }
    };

    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "-cp" || arg == "-classpath" || arg == "--class-path" {
            if let Some(cp_val) = args.get(i + 1) {
                for p in std::env::split_paths(cp_val) {
                    push_unique(p);
                }
            }
            i += 2;
            continue;
        }
        for prefix in ["-cp=", "-classpath=", "--class-path="] {
            if let Some(cp_val) = arg.strip_prefix(prefix) {
                for p in std::env::split_paths(cp_val) {
                    push_unique(p);
                }
            }
        }
        i += 1;
    }

    if let Some(root) = project_root {
        push_unique(root.to_path_buf());
    }
    roots
}

/// Audit blind spots from an existing `manifest.json` file and a recorded syscall trace file.
pub fn audit_blindspots_from_files(
    manifest_path: &Path,
    trace_path: &Path,
    project_root: Option<&Path>,
    include_runtime_libs: bool,
) -> Result<BlindSpotReport> {
    let manifest = InputManifest::read_from_file(manifest_path)?;
    let raw_trace = fs::read_to_string(trace_path)
        .with_context(|| format!("failed to read syscall trace {}", trace_path.display()))?;
    let os_opens = parse_syscall_trace(&raw_trace);
    Ok(compare_manifest_against_os_opens(
        &manifest,
        &os_opens,
        project_root,
        include_runtime_libs,
    ))
}

fn finalize_blindspot_report(
    manifest: &InputManifest,
    traced: SyscallTraceOutput,
    manifest_path: &Path,
    program: &str,
    args: &[String],
    project_root: Option<&Path>,
    include_runtime_libs: bool,
) -> Result<BlindSpotReport> {
    let mut report = compare_manifest_against_os_opens(
        manifest,
        &traced.os_opens,
        project_root,
        include_runtime_libs,
    );
    report.tracer_available = traced.tracer_available;

    if traced.tracer_available {
        report.tracer_note = traced.note;
        return Ok(report);
    }

    let reason = traced
        .note
        .unwrap_or_else(|| "OS syscall tracer unavailable".to_string());
    report.os_syscall_coverage = OsSyscallCoverage::Unavailable {
        reason: reason.clone(),
    };

    let jni_out_path = match manifest_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join("jni-observations.json"),
        _ => PathBuf::from("jni-observations.json"),
    };

    if !jni_out_path.is_file() {
        if let Some(jvm_args) = inject_jni_observe_jvm_args(program, args, &jni_out_path) {
            let mut cmd = Command::new(program);
            cmd.args(&jvm_args);
            if let Some(dir) = project_root {
                cmd.current_dir(dir);
            }
            let _ = cmd.output();
        }
    }

    let (observations, source) = if jni_out_path.is_file() {
        let raw = fs::read_to_string(&jni_out_path).with_context(|| {
            format!(
                "failed to read JNI observations {}",
                jni_out_path.display()
            )
        })?;
        (parse_jni_observations_json(&raw)?, "jni_observer")
    } else {
        let search_roots = extract_classpath_roots(args, project_root);
        (
            scan_jvm_native_boundaries_fallback(&search_roots),
            "static_scan",
        )
    };

    let jni_cov = build_java_jni_coverage(manifest, &observations, source, project_root);
    report.coverage_pct = jni_cov.coverage_pct.unwrap_or(0.0);
    let jni_pct_desc = jni_cov
        .coverage_pct
        .map(|p| format!("{p:.1}%"))
        .unwrap_or_else(|| "n/a".to_string());
    report.tracer_note = Some(format!(
        "os_syscall_coverage=Unavailable ({reason}); fallback=java_jni_coverage (source={}, coverage={}, libraries={}, calls={})",
        jni_cov.source,
        jni_pct_desc,
        jni_cov.observed_native_libraries.len(),
        jni_cov.observed_native_calls.len(),
    ));
    report.java_jni_coverage = Some(jni_cov);

    Ok(report)
}

/// Execute `program` under an OS syscall tracer (when available) and diff against `manifest_path`.
///
/// When the OS syscall tracer is unavailable (e.g. macOS SIP blocking `dtrace`), records
/// [`OsSyscallCoverage::Unavailable`] and falls back to Java/JNI-boundary observations.
pub fn audit_blindspots_command(
    manifest_path: &Path,
    program: &str,
    args: &[String],
    project_root: Option<&Path>,
    include_runtime_libs: bool,
) -> Result<BlindSpotReport> {
    let manifest = InputManifest::read_from_file(manifest_path)?;
    let traced = run_syscall_trace_command(program, args, project_root, &[])?;
    finalize_blindspot_report(
        &manifest,
        traced,
        manifest_path,
        program,
        args,
        project_root,
        include_runtime_libs,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn parses_strace_dtruss_fs_usage_and_json_traces() {
        let strace_raw = r#"
1001 openat(AT_FDCWD, "/etc/ld.so.cache", O_RDONLY|O_CLOEXEC) = 3
1001 open("/app/config.yaml", O_RDONLY) = 4
1001 openat(AT_FDCWD, "/app/missing.txt", O_RDONLY) = -1 ENOENT (No such file or directory)
"#;
        let parsed = parse_syscall_trace(strace_raw);
        assert_eq!(
            parsed,
            vec![
                "/app/config.yaml".to_string(),
                "/etc/ld.so.cache".to_string(),
            ]
        );

        let dtruss_raw = r#"
open("/Users/dev/proj/secret.key\0", 0x0, 0x1B6) = 3 0
open_nocancel("/usr/lib/libSystem.B.dylib\0", 0x0, 0x0) = 4 0
stat64("/app/ignored", 0x7ffee) = 0 0
"#;
        let dtruss_parsed = parse_syscall_trace(dtruss_raw);
        assert_eq!(
            dtruss_parsed,
            vec![
                "/Users/dev/proj/secret.key".to_string(),
                "/usr/lib/libSystem.B.dylib".to_string(),
            ]
        );

        let fs_usage_raw =
            "12:00:00.123  open              F=5        (R_____)  /tmp/native.dat   0.000010   java.42\n";
        assert_eq!(
            parse_syscall_trace(fs_usage_raw),
            vec!["/tmp/native.dat".to_string()]
        );

        let json_raw = r#"["/a/1.txt", "/b/2.txt", "/a/1.txt"]"#;
        assert_eq!(
            parse_syscall_trace(json_raw),
            vec!["/a/1.txt".to_string(), "/b/2.txt".to_string()]
        );
    }

    #[test]
    fn compares_manifest_against_os_opens_and_filters_runtime_libs() {
        let mut manifest = InputManifest::new();
        manifest
            .files_read
            .insert("config/app.yaml".to_string(), Some("sha256:aa".to_string()));
        manifest
            .files_read
            .insert("unused/declared.txt".to_string(), None);

        let os_opens = vec![
            "/repo/config/app.yaml".to_string(),
            "/repo/native/libfoo.dat".to_string(),
            "/tmp/scratch.lock".to_string(),
            "/usr/lib/libc.so.6".to_string(),
            "/Library/Frameworks/Python.framework/Versions/3.12/lib/python3.12/os.py".to_string(),
        ];

        let filtered = compare_manifest_against_os_opens(
            &manifest,
            &os_opens,
            Some(Path::new("/repo")),
            false,
        );
        assert_eq!(filtered.total_os_opens, 5);
        assert_eq!(filtered.filtered_os_opens, 3);
        assert_eq!(filtered.matched_count, 1);
        assert_eq!(filtered.coverage_pct, 33.3);
        assert_eq!(filtered.unobserved_native_opens.len(), 2);
        assert_eq!(
            filtered.unobserved_native_opens[0],
            BlindSpotEntry {
                path: "/tmp/scratch.lock".to_string(),
                category: BlindSpotCategory::TempFile,
                reason: "Temporary directory file opened outside recorded manifest".to_string(),
            }
        );
        assert_eq!(
            filtered.unobserved_native_opens[1],
            BlindSpotEntry {
                path: "native/libfoo.dat".to_string(),
                category: BlindSpotCategory::WorkspaceFile,
                reason: "Workspace file opened without manifest tracking".to_string(),
            }
        );
        assert_eq!(
            filtered.manifest_only,
            vec!["unused/declared.txt".to_string()]
        );

        let with_runtime = compare_manifest_against_os_opens(
            &manifest,
            &os_opens,
            Some(Path::new("/repo")),
            true,
        );
        assert_eq!(with_runtime.filtered_os_opens, 5);
        assert_eq!(with_runtime.unobserved_native_opens.len(), 4);
    }

    #[test]
    fn audit_from_files_reads_manifest_and_trace() {
        let dir = tempdir().unwrap();
        let manifest_path = dir.path().join("manifest.json");
        let trace_path = dir.path().join("trace.log");

        let mut manifest = InputManifest::new();
        manifest
            .files_read
            .insert("data/input.json".to_string(), None);
        manifest.write_to_file(&manifest_path).unwrap();

        fs::write(
            &trace_path,
            "openat(AT_FDCWD, \"/proj/data/input.json\", O_RDONLY) = 3\n",
        )
        .unwrap();

        let report = audit_blindspots_from_files(
            &manifest_path,
            &trace_path,
            Some(Path::new("/proj")),
            false,
        )
        .unwrap();
        assert_eq!(report.matched_count, 1);
        assert_eq!(report.coverage_pct, 100.0);
        assert!(report.unobserved_native_opens.is_empty());
        assert_eq!(
            report.os_syscall_coverage,
            OsSyscallCoverage::Available {
                coverage_pct: 100.0,
                matched_count: 1,
                filtered_os_opens: 1,
                total_os_opens: 1,
            }
        );
        assert!(report.java_jni_coverage.is_none());
    }

    #[test]
    fn parses_csrutil_status_outputs() {
        assert_eq!(
            parse_csrutil_status("System Integrity Protection status: enabled.\n"),
            Some(true)
        );
        assert_eq!(
            parse_csrutil_status("System Integrity Protection status: disabled.\n"),
            Some(false)
        );
        assert_eq!(
            parse_csrutil_status(
                "System Integrity Protection status: unknown (Custom Configuration).\nConfiguration:\n\tDTrace: disabled\n"
            ),
            Some(true)
        );
        assert_eq!(parse_csrutil_status("csrutil: command failed"), None);
    }

    #[test]
    fn detects_dtrace_sip_and_privilege_errors() {
        assert!(is_dtrace_sip_or_privilege_error(
            "dtrace: failed to initialize dtrace: DTrace requires additional privileges"
        ));
        assert!(is_dtrace_sip_or_privilege_error(
            "dtrace: failed because System Integrity Protection is enabled"
        ));
        assert!(is_dtrace_sip_or_privilege_error(
            "strace: ptrace(PTRACE_TRACEME, ...): Operation not permitted"
        ));
        assert!(!is_dtrace_sip_or_privilege_error(
            "openat(AT_FDCWD, \"/app/config.yaml\", O_RDONLY) = 3"
        ));
    }

    #[test]
    fn parses_jni_observations_json_array_and_object_schemas() {
        let array_json = r#"[
            {"kind": "System.load", "path": "/repo/native/libfoo.dylib", "caller": "com.example.App"},
            {"type": "native_method", "className": "com.example.Native", "method": "bar"}
        ]"#;
        let from_array = parse_jni_observations_json(array_json).unwrap();
        assert_eq!(from_array.len(), 2);
        assert!(from_array.iter().any(|o| o.target == "/repo/native/libfoo.dylib" && o.kind == "System.load"));
        assert!(from_array.iter().any(|o| o.target == "com.example.Native.bar" && o.kind == "native_method"));

        let obj_json = r#"{
            "observations": [
                {"event": "loadLibrary", "target": "sqlitejdbc", "caller": "org.sqlite.SQLiteJDBCLoader"}
            ],
            "libraries": ["/opt/native/libcrypto.dylib"],
            "nativeLibraries": ["zstd"],
            "nativeMethods": [
                {"className": "org.sqlite.NativeDB", "method": "open"}
            ]
        }"#;
        let from_obj = parse_jni_observations_json(obj_json).unwrap();
        assert_eq!(from_obj.len(), 4);
        assert!(from_obj.iter().any(|o| o.target == "sqlitejdbc"));
        assert!(from_obj.iter().any(|o| o.target == "/opt/native/libcrypto.dylib" && o.kind == "native_library"));
        assert!(from_obj.iter().any(|o| o.target == "zstd" && o.kind == "native_library"));
        assert!(from_obj.iter().any(|o| o.target == "org.sqlite.NativeDB.open" && o.kind == "native_method"));
    }

    #[test]
    fn parses_rewind_jni_observer_v1_schema_without_losing_fields() {
        let observer_json = r#"{
            "schemaVersion": "rewind-jni-observations/v1",
            "enabled": true,
            "loadedLibraries": [
                {
                    "method": "System.loadLibrary",
                    "library": "sqlitejdbc",
                    "loc": "org/sqlite/SQLiteJDBCLoader.loadNativeLibrary:120",
                    "count": 1
                },
                {
                    "method": "System.load",
                    "path": "/opt/native/libcrypto.dylib",
                    "loc": "com/example/CryptoInit.<clinit>:18",
                    "count": 1
                }
            ],
            "nativeCalls": [
                {
                    "category": "unsafe",
                    "owner": "sun/misc/Unsafe",
                    "method": "allocateMemory",
                    "descriptor": "(J)J",
                    "loc": "com/example/OffHeapBuffer.alloc:42",
                    "count": 3
                },
                {
                    "category": "process",
                    "owner": "java/lang/ProcessBuilder",
                    "method": "start",
                    "descriptor": "()Ljava/lang/Process;",
                    "loc": "com/example/Runner.exec:15",
                    "count": 1
                }
            ],
            "declaredNativeMethods": [
                "com/example/NativeBridge#bar()V"
            ],
            "summary": {
                "totalLibraryLoads": 2,
                "totalNativeCalls": 4,
                "uniqueNativeBoundaries": 2,
                "categories": {"process": 1, "unsafe": 3}
            }
        }"#;

        let parsed = parse_jni_observations_json(observer_json).unwrap();
        assert_eq!(parsed.len(), 5);

        assert!(parsed.contains(&JniBoundaryObservation {
            kind: "native_library".to_string(),
            target: "sqlitejdbc".to_string(),
            caller: Some("org/sqlite/SQLiteJDBCLoader.loadNativeLibrary:120".to_string()),
            source: None,
        }));
        assert!(parsed.contains(&JniBoundaryObservation {
            kind: "native_library".to_string(),
            target: "/opt/native/libcrypto.dylib".to_string(),
            caller: Some("com/example/CryptoInit.<clinit>:18".to_string()),
            source: None,
        }));
        assert!(parsed.contains(&JniBoundaryObservation {
            kind: "unsafe".to_string(),
            target: "sun/misc/Unsafe.allocateMemory".to_string(),
            caller: Some("com/example/OffHeapBuffer.alloc:42".to_string()),
            source: None,
        }));
        assert!(parsed.contains(&JniBoundaryObservation {
            kind: "process".to_string(),
            target: "java/lang/ProcessBuilder.start".to_string(),
            caller: Some("com/example/Runner.exec:15".to_string()),
            source: None,
        }));
        assert!(parsed.contains(&JniBoundaryObservation {
            kind: "native_method".to_string(),
            target: "com/example/NativeBridge#bar()V".to_string(),
            caller: None,
            source: None,
        }));
    }

    #[test]
    fn injects_jni_observe_args_only_for_jvm_commands() {
        let out_path = Path::new("/tmp/run1/jni-observations.json");

        assert_eq!(
            inject_jni_observe_jvm_args(
                "python3",
                &["-m".into(), "pytest".into()],
                out_path
            ),
            None
        );

        let java_args = vec![
            "-Xmx256m".to_string(),
            "-cp".to_string(),
            "build/classes".to_string(),
            "com.example.Main".to_string(),
            "--arg".to_string(),
        ];
        assert_eq!(
            inject_jni_observe_jvm_args("/Library/Java/Home/bin/java", &java_args, out_path),
            Some(vec![
                "-Xmx256m".to_string(),
                "-cp".to_string(),
                "build/classes".to_string(),
                "-Drewind.jniObserve=true".to_string(),
                "-Drewind.jniObserveOut=/tmp/run1/jni-observations.json".to_string(),
                "com.example.Main".to_string(),
                "--arg".to_string(),
            ])
        );

        let jar_args = vec!["-jar".to_string(), "app.jar".to_string()];
        assert_eq!(
            inject_jni_observe_jvm_args("java.exe", &jar_args, out_path),
            Some(vec![
                "-Drewind.jniObserve=true".to_string(),
                "-Drewind.jniObserveOut=/tmp/run1/jni-observations.json".to_string(),
                "-jar".to_string(),
                "app.jar".to_string(),
            ])
        );

        let mod_args = vec!["-m".to_string(), "com.example/Main".to_string()];
        assert_eq!(
            inject_jni_observe_jvm_args("java", &mod_args, out_path),
            Some(vec![
                "-Drewind.jniObserve=true".to_string(),
                "-Drewind.jniObserveOut=/tmp/run1/jni-observations.json".to_string(),
                "-m".to_string(),
                "com.example/Main".to_string(),
            ])
        );

        let agent_args = vec![
            "-javaagent:/tmp/agent.jar".to_string(),
            "-Drewind.jniObserve=true".to_string(),
            "-Drewind.jniObserveOut=/tmp/run1/jni-observations.json".to_string(),
            "com.example.Main".to_string(),
        ];
        assert_eq!(
            inject_jni_observe_jvm_args("/usr/bin/custom-launcher", &agent_args, out_path),
            Some(agent_args)
        );
    }

    #[test]
    fn scans_jvm_native_boundaries_fallback_in_source_and_bytecode() {
        let dir = tempdir().unwrap();
        let src_dir = dir.path().join("src/main/java/com/example");
        fs::create_dir_all(&src_dir).unwrap();
        fs::write(
            src_dir.join("NativeBridge.java"),
            r#"
package com.example;
public class NativeBridge {
    static {
        System.loadLibrary("foo");
    }
    public static native void bar();
}
"#,
        )
        .unwrap();

        let classes_dir = dir.path().join("classes");
        fs::create_dir_all(&classes_dir).unwrap();
        fs::write(
            classes_dir.join("BytecodeMarker.class"),
            b"\xCA\xFE\xBA\xBEjava/lang/System\x01\x00\x04loadloadLibraryNativeLibrary",
        )
        .unwrap();

        // Ignored build/target directories under project root should be skipped.
        let skipped_dir = dir.path().join("target/generated");
        fs::create_dir_all(&skipped_dir).unwrap();
        fs::write(
            skipped_dir.join("Ignored.java"),
            "class Ignored { static { System.loadLibrary(\"ignored_lib\"); } }\n",
        )
        .unwrap();

        let obs = scan_jvm_native_boundaries_fallback(&[dir.path().to_path_buf()]);
        assert!(obs.iter().any(|o| o.kind == "native_library" && o.target == "foo"));
        assert!(obs.iter().any(|o| o.kind == "native_method" && o.target == "NativeBridge.bar"));
        assert!(obs.iter().any(|o| o.target == "loadLibrary"));
        assert!(obs.iter().any(|o| o.target == "NativeLibrary"));
        assert!(obs.iter().any(|o| o.target == "java/lang/System"));
        assert!(!obs.iter().any(|o| o.target == "ignored_lib"));
    }

    #[test]
    fn macos_sip_fallback_separates_os_unavailable_from_java_jni_coverage() {
        let dir = tempdir().unwrap();
        let manifest_path = dir.path().join("manifest.json");
        let jni_obs_path = dir.path().join("jni-observations.json");

        let mut manifest = InputManifest::new();
        manifest
            .files_read
            .insert("native/libfoo.dylib".to_string(), Some("sha256:1234".to_string()));
        manifest.write_to_file(&manifest_path).unwrap();

        fs::write(
            &jni_obs_path,
            serde_json::to_string_pretty(&serde_json::json!({
                "libraries": [format!("{}/native/libfoo.dylib", dir.path().display())],
                "nativeMethods": [
                    {"className": "com.example.NativeBridge", "method": "bar"}
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        let traced = SyscallTraceOutput {
            tracer_available: false,
            exit_code: None,
            os_opens: Vec::new(),
            note: Some("macOS SIP blocks dtrace".to_string()),
        };
        let report = finalize_blindspot_report(
            &manifest,
            traced,
            &manifest_path,
            "java",
            &["-cp".into(), "build/classes".into(), "com.example.Main".into()],
            Some(dir.path()),
            false,
        )
        .unwrap();

        assert!(!report.tracer_available);
        assert_eq!(
            report.os_syscall_coverage,
            OsSyscallCoverage::Unavailable {
                reason: "macOS SIP blocks dtrace".to_string(),
            }
        );

        let jni = report.java_jni_coverage.as_ref().expect("jni coverage");
        assert!(jni.available);
        assert_eq!(jni.source, "jni_observer");
        assert_eq!(jni.observed_native_libraries.len(), 1);
        assert_eq!(jni.observed_native_calls.len(), 1);
        assert_eq!(jni.matched_manifest_entries, 1);
        assert_eq!(jni.total_observed_boundaries, 2);
        assert_eq!(jni.coverage_pct, Some(50.0));
        assert_eq!(report.coverage_pct, 50.0);
        assert!(jni
            .caveat
            .contains("Kernel-level syscalls outside the JVM/JNI boundary were not traced"));

        let summary = report.format_human_summary();
        assert!(summary.contains("os_syscall_coverage: Unavailable (macOS SIP blocks dtrace)"));
        // Verify the OS syscall line never falsely prints 0%.
        let os_line = summary.lines().next().unwrap();
        assert!(!os_line.contains("0%"));
        assert!(!os_line.contains("0.0%"));
        assert!(summary.contains("java_jni_coverage: 50.0%"));
        assert!(summary.contains("native_libraries=1, native_calls=1"));
        assert!(summary.contains(&jni.caveat));
    }
}
