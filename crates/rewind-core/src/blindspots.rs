//! Syscall-trace (`strace` / `dtruss` / `fs_usage`) blind-spot audit against `InputManifest`.

use crate::manifest::InputManifest;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path};
use std::process::Command;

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
    }
}

/// Attempt to run `strace` (Linux) or `dtruss` (macOS) around `program args`,
/// falling back gracefully if the tracer binary is missing or lacks privileges.
pub fn run_syscall_trace_command(
    program: &str,
    args: &[String],
    cwd: Option<&Path>,
    env: &[(String, String)],
) -> Result<SyscallTraceOutput> {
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
    let privilege_denied = stderr.contains("requires additional privileges")
        || stderr.contains("Operation not permitted")
        || stderr.contains("ptrace");

    if privilege_denied && !output.status.success() {
        return Ok(SyscallTraceOutput {
            tracer_available: false,
            exit_code: output.status.code(),
            os_opens: Vec::new(),
            note: Some(format!(
                "syscall tracer lacked privileges: {}",
                stderr.lines().next().unwrap_or("permission denied")
            )),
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

/// Execute `program` under an OS syscall tracer (when available) and diff against `manifest_path`.
pub fn audit_blindspots_command(
    manifest_path: &Path,
    program: &str,
    args: &[String],
    project_root: Option<&Path>,
    include_runtime_libs: bool,
) -> Result<BlindSpotReport> {
    let manifest = InputManifest::read_from_file(manifest_path)?;
    let traced = run_syscall_trace_command(program, args, project_root, &[])?;
    let mut report = compare_manifest_against_os_opens(
        &manifest,
        &traced.os_opens,
        project_root,
        include_runtime_libs,
    );
    report.tracer_available = traced.tracer_available;
    report.tracer_note = traced.note;
    if !traced.tracer_available {
        report.coverage_pct = 0.0;
    }
    Ok(report)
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
    }
}
