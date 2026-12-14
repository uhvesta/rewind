use crate::schema::{
    PerturbationConfig, RuntimeKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
};
use anyhow::{Context, Result};
use rayon::prelude::*;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime};

/// Prefix applied to `inputs_hash` when an input tree contains an unresolvable/cyclic symlink
/// or unexpanded classpath wildcard whose contents cannot be safely cached.
pub const UNCACHEABLE_INPUTS_HASH_PREFIX: &str = "uncacheable:";

/// Returns `true` when `inputs_hash` came from incomplete/uncacheable input discovery.
pub fn is_uncacheable_inputs_hash(inputs_hash: &str) -> bool {
    inputs_hash.starts_with(UNCACHEABLE_INPUTS_HASH_PREFIX)
}

const MAX_SYMLINK_DIR_HOPS: usize = 256;

const PYTHON_EXCLUDED_DIRS: &[&str] = &[
    ".venv",
    ".rewind",
    ".rewind-rt",
    "__pycache__",
    ".pytest_cache",
    ".git",
    "target",
];

pub fn hash_file_sha256(path: &Path) -> Result<[u8; 32]> {
    let file =
        File::open(path).with_context(|| format!("failed to open {} for hashing", path.display()))?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

fn to_posix_relative(root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

fn feed_common_header(
    hasher: &mut Sha256,
    runtime: RuntimeKind,
    runtime_version: &str,
    target: &str,
    max_steps: u64,
    timeout_virtual_ns: u64,
    virtual_cpus: u32,
    timezone: &str,
    locale: &str,
) {
    hasher.update(b"rewind-inputs-v1\0");
    hasher.update(runtime.to_string().as_bytes());
    hasher.update(b"\0");
    hasher.update(runtime_version.as_bytes());
    hasher.update(b"\0");
    hasher.update(target.as_bytes());
    hasher.update(b"\0");
    hasher.update(max_steps.to_le_bytes());
    hasher.update(b"\0");
    hasher.update(timeout_virtual_ns.to_le_bytes());
    hasher.update(b"\0");
    hasher.update(b"host\0");
    hasher.update(virtual_cpus.to_le_bytes());
    hasher.update(b"\0");
    hasher.update(timezone.as_bytes());
    hasher.update(b"\0");
    hasher.update(locale.as_bytes());
    hasher.update(b"\0");
}

/// Feed non-default perturbation settings into the inputs hash stream.
/// Feeds nothing when `perturbations.is_default()` is true so legacy `inputsHash` is preserved.
pub fn feed_perturbations(hasher: &mut Sha256, perturbations: &PerturbationConfig) {
    if perturbations.is_default() {
        return;
    }
    hasher.update(b"perturbations-v1\0");
    hasher.update([u8::from(perturbations.clock_chaos)]);
    hasher.update(b"\0");
    match perturbations.clock_epoch {
        Some(epoch) => {
            hasher.update(b"1:");
            hasher.update(epoch.as_str().as_bytes());
        }
        None => hasher.update(b"0"),
    }
    hasher.update(b"\0");
    hasher.update([u8::from(perturbations.listdir_shuffle)]);
    hasher.update(b"\0");
    hasher.update([u8::from(perturbations.hermetic_fs)]);
    hasher.update(b"\0");
    hasher.update([u8::from(perturbations.fail_on_unhermetic_fs)]);
    hasher.update(b"\0");
    hasher.update([u8::from(perturbations.scrub_env)]);
    hasher.update(b"\0");
    hasher.update([u8::from(perturbations.gc_chaos)]);
    hasher.update(b"\0");
    match perturbations.test_order_seed {
        Some(seed) => {
            hasher.update(b"1:");
            hasher.update(seed.to_le_bytes());
        }
        None => hasher.update(b"0"),
    }
    hasher.update(b"\0");
    hasher.update([u8::from(perturbations.check_state_leak)]);
    hasher.update(b"\0");
    hasher.update([u8::from(perturbations.detect_subprocess)]);
    hasher.update(b"\0");
    if perturbations.detect_lock_cycles
        || perturbations.detect_races
        || perturbations.check_resource_leaks
        || perturbations.cancel_chaos
        || perturbations.seed_entropy
    {
        hasher.update(b"perturbations-v2\0");
        hasher.update([u8::from(perturbations.detect_lock_cycles)]);
        hasher.update(b"\0");
        hasher.update([u8::from(perturbations.detect_races)]);
        hasher.update(b"\0");
        hasher.update([u8::from(perturbations.check_resource_leaks)]);
        hasher.update(b"\0");
        hasher.update([u8::from(perturbations.cancel_chaos)]);
        hasher.update(b"\0");
        hasher.update([u8::from(perturbations.seed_entropy)]);
        hasher.update(b"\0");
    }
    if perturbations.spurious_wakeups
        || perturbations.stale_reads
        || perturbations.timeout_chaos
        || perturbations.interrupt_chaos
    {
        hasher.update(b"perturbations-v3\0");
        hasher.update([u8::from(perturbations.spurious_wakeups)]);
        hasher.update(b"\0");
        hasher.update([u8::from(perturbations.stale_reads)]);
        hasher.update(b"\0");
        hasher.update([u8::from(perturbations.timeout_chaos)]);
        hasher.update(b"\0");
        hasher.update([u8::from(perturbations.interrupt_chaos)]);
        hasher.update(b"\0");
    }
    if perturbations.collection_shuffle
        || perturbations.check_static_mutation
        || perturbations.detect_port_leaks
        || perturbations.detect_check_then_act
        || perturbations.detect_fragile_asserts
        || perturbations.shuffle_classpath
    {
        hasher.update(b"perturbations-v4\0");
        hasher.update([u8::from(perturbations.collection_shuffle)]);
        hasher.update(b"\0");
        hasher.update([u8::from(perturbations.check_static_mutation)]);
        hasher.update(b"\0");
        hasher.update([u8::from(perturbations.detect_port_leaks)]);
        hasher.update(b"\0");
        hasher.update([u8::from(perturbations.detect_check_then_act)]);
        hasher.update(b"\0");
        hasher.update([u8::from(perturbations.detect_fragile_asserts)]);
        hasher.update(b"\0");
        hasher.update([u8::from(perturbations.shuffle_classpath)]);
        hasher.update(b"\0");
    }
    if perturbations.step_cost_ns.is_some()
        || perturbations.sleep_jitter_pct.is_some()
        || perturbations.fail_on_unmanaged
    {
        hasher.update(b"perturbations-v5\0");
        match perturbations.step_cost_ns {
            Some(cost) => {
                hasher.update(b"1:");
                hasher.update(cost.to_le_bytes());
            }
            None => hasher.update(b"0"),
        }
        hasher.update(b"\0");
        match perturbations.sleep_jitter_pct {
            Some(pct) => {
                hasher.update(b"1:");
                hasher.update(pct.to_le_bytes());
            }
            None => hasher.update(b"0"),
        }
        hasher.update(b"\0");
        hasher.update([u8::from(perturbations.fail_on_unmanaged)]);
        hasher.update(b"\0");
    }
    if perturbations.unmanaged_policy.is_some()
        || perturbations.executor_descriptors.is_some()
        || perturbations.queue_delay_max_ms.is_some()
        || !perturbations.fault_specs.is_empty()
    {
        hasher.update(b"perturbations-v6\0");
        match perturbations.unmanaged_policy {
            Some(policy) => {
                let bytes = policy.as_str().as_bytes();
                hasher.update(b"1:");
                hasher.update((bytes.len() as u64).to_le_bytes());
                hasher.update(bytes);
            }
            None => hasher.update(b"0"),
        }
        hasher.update(b"\0");
        match perturbations.executor_descriptors.as_deref() {
            Some(path) => {
                let bytes = path.as_bytes();
                hasher.update(b"1:");
                hasher.update((bytes.len() as u64).to_le_bytes());
                hasher.update(bytes);
            }
            None => hasher.update(b"0"),
        }
        hasher.update(b"\0");
        match perturbations.queue_delay_max_ms {
            Some(max_ms) => {
                hasher.update(b"1:");
                hasher.update(max_ms.to_le_bytes());
            }
            None => hasher.update(b"0"),
        }
        hasher.update(b"\0");
        hasher.update((perturbations.fault_specs.len() as u64).to_le_bytes());
        hasher.update(b"\0");
        for rule in &perturbations.fault_specs {
            let canonical = serde_json::to_vec(rule).unwrap_or_default();
            hasher.update((canonical.len() as u64).to_le_bytes());
            hasher.update(&canonical);
            hasher.update(b"\0");
        }
    }
    if perturbations.sql_row_shuffle
        || perturbations.detect_fs_case_mismatch
        || perturbations.check_obstruction_freedom
        || perturbations.tz_chaos
        || perturbations.locale_chaos
        || perturbations.fs_chaos
        || perturbations.dns_chaos
        || perturbations.net_record
        || perturbations.net_replay
        || perturbations.propagate_children
    {
        hasher.update(b"perturbations-v7\0");
        for flag in [
            perturbations.sql_row_shuffle,
            perturbations.detect_fs_case_mismatch,
            perturbations.check_obstruction_freedom,
            perturbations.tz_chaos,
            perturbations.locale_chaos,
            perturbations.fs_chaos,
            perturbations.dns_chaos,
            perturbations.net_record,
            perturbations.net_replay,
            perturbations.propagate_children,
        ] {
            hasher.update([u8::from(flag)]);
            hasher.update(b"\0");
        }
    }
    if perturbations.sleep_scale_factor.is_some() || perturbations.sleep_scale_site.is_some() {
        hasher.update(b"perturbations-v8\0");
        for value in [
            perturbations.sleep_scale_factor.as_deref(),
            perturbations.sleep_scale_site.as_deref(),
        ] {
            match value {
                Some(v) => {
                    hasher.update(b"1:");
                    hasher.update((v.len() as u64).to_le_bytes());
                    hasher.update(v.as_bytes());
                }
                None => hasher.update(b"0"),
            }
            hasher.update(b"\0");
        }
    }
}

fn feed_executor_descriptors_file(
    hasher: &mut Sha256,
    perturbations: &PerturbationConfig,
) -> Result<()> {
    if let Some(path_str) = perturbations.executor_descriptors.as_deref() {
        let path = Path::new(path_str);
        if path.is_file() {
            let digest = hash_file_sha256(path)?;
            hasher.update(b"executor-descriptors-file\0");
            hasher.update(digest);
            hasher.update(b"\0");
        }
    }
    Ok(())
}

fn is_excluded_py_name(name: &OsStr) -> bool {
    name.to_str()
        .is_some_and(|s| PYTHON_EXCLUDED_DIRS.contains(&s))
}

#[derive(Default)]
struct TreeWalkOutput {
    files: Vec<(String, PathBuf)>,
    symlink_entries: Vec<(String, String)>,
    uncacheable: bool,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum TreeWalkFilter {
    PythonProject,
    PythonExtraRoot,
    AllFiles,
}

fn is_python_config_filename(path: &Path) -> bool {
    path.file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|n| matches!(n, "pytest.ini" | ".pytest.ini" | "setup.cfg" | "tox.ini"))
}

/// Returns `true` for Python source files (`.py`) and compiled native extension libraries
/// (`.so`, `.pyd`, `.dylib`, `.dll`) loaded directly from project, workspace, or `PYTHONPATH`
/// directories.
pub fn is_python_source_or_native_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|ext| {
            ext == "py"
                || ext.eq_ignore_ascii_case("so")
                || ext.eq_ignore_ascii_case("pyd")
                || ext.eq_ignore_ascii_case("dylib")
                || ext.eq_ignore_ascii_case("dll")
        })
}

fn should_collect_file(path: &Path, filter: TreeWalkFilter) -> bool {
    match filter {
        TreeWalkFilter::PythonProject => {
            is_python_source_or_native_extension(path)
                || is_python_config_filename(path)
                || path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n == "pyproject.toml")
        }
        TreeWalkFilter::PythonExtraRoot => {
            is_python_source_or_native_extension(path)
                || is_python_config_filename(path)
                || path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n == "pyproject.toml" || n == "uv.lock")
        }
        TreeWalkFilter::AllFiles => true,
    }
}

fn collect_tree_recursive(
    root: &Path,
    dir: &Path,
    label_prefix: &str,
    filter: TreeWalkFilter,
    skip_subtree_canon: Option<&Path>,
    ancestors: &mut Vec<PathBuf>,
    followed_symlinks: &mut usize,
    out: &mut TreeWalkOutput,
) -> Result<()> {
    let mut entries: Vec<fs::DirEntry> = match fs::read_dir(dir) {
        Ok(rd) => rd.collect::<std::io::Result<Vec<_>>>()?,
        Err(_) => {
            out.uncacheable = true;
            return Ok(());
        }
    };
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let name = entry.file_name();
        let path = entry.path();
        let rel = to_posix_relative(root, &path);
        let labelled_rel = if label_prefix.is_empty() {
            rel.clone()
        } else {
            format!("{label_prefix}{rel}")
        };
        let ft = match entry.file_type() {
            Ok(ft) => ft,
            Err(_) => {
                out.uncacheable = true;
                continue;
            }
        };

        if ft.is_symlink() {
            let target_str = fs::read_link(&path)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|e| format!("<unreadable:{e}>"));
            match fs::metadata(&path) {
                Ok(meta) if meta.is_file() => {
                    if should_collect_file(&path, filter) {
                        out.symlink_entries
                            .push((labelled_rel.clone(), format!("file:{target_str}")));
                        out.files.push((labelled_rel, path));
                    }
                }
                Ok(meta) if meta.is_dir() => {
                    if matches!(
                        filter,
                        TreeWalkFilter::PythonProject | TreeWalkFilter::PythonExtraRoot
                    ) && is_excluded_py_name(&name)
                    {
                        continue;
                    }
                    let Ok(canon) = fs::canonicalize(&path) else {
                        out.symlink_entries
                            .push((labelled_rel, format!("unresolved-dir:{target_str}")));
                        out.uncacheable = true;
                        continue;
                    };
                    if skip_subtree_canon.is_some_and(|skip| canon == skip || canon.starts_with(skip)) {
                        continue;
                    }
                    if ancestors.contains(&canon) {
                        out.symlink_entries
                            .push((labelled_rel, format!("cycle:{target_str}")));
                        out.uncacheable = true;
                        continue;
                    }
                    if *followed_symlinks >= MAX_SYMLINK_DIR_HOPS {
                        out.symlink_entries
                            .push((labelled_rel, format!("symlink-limit:{target_str}")));
                        out.uncacheable = true;
                        continue;
                    }
                    out.symlink_entries
                        .push((labelled_rel, format!("dir:{target_str}")));
                    *followed_symlinks += 1;
                    ancestors.push(canon);
                    collect_tree_recursive(
                        root,
                        &path,
                        label_prefix,
                        filter,
                        skip_subtree_canon,
                        ancestors,
                        followed_symlinks,
                        out,
                    )?;
                    ancestors.pop();
                }
                Ok(_) => {
                    out.symlink_entries
                        .push((labelled_rel, format!("special:{target_str}")));
                    out.uncacheable = true;
                }
                Err(_) => {
                    // Skip broken symlinks inside excluded Python dirs (e.g. .venv).
                    if matches!(
                        filter,
                        TreeWalkFilter::PythonProject | TreeWalkFilter::PythonExtraRoot
                    ) && is_excluded_py_name(&name)
                    {
                        continue;
                    }
                    out.symlink_entries
                        .push((labelled_rel, format!("unresolved:{target_str}")));
                    out.uncacheable = true;
                }
            }
        } else if ft.is_dir() {
            if matches!(
                filter,
                TreeWalkFilter::PythonProject | TreeWalkFilter::PythonExtraRoot
            ) && is_excluded_py_name(&name)
            {
                continue;
            }
            if let Some(skip) = skip_subtree_canon {
                if let Ok(canon) = fs::canonicalize(&path) {
                    if canon == skip {
                        continue;
                    }
                }
            }
            let pushed = if let Ok(canon) = fs::canonicalize(&path) {
                ancestors.push(canon);
                true
            } else {
                false
            };
            collect_tree_recursive(
                root,
                &path,
                label_prefix,
                filter,
                skip_subtree_canon,
                ancestors,
                followed_symlinks,
                out,
            )?;
            if pushed {
                ancestors.pop();
            }
        } else if ft.is_file() && should_collect_file(&path, filter) {
            out.files.push((labelled_rel, path));
        }
    }

    Ok(())
}

fn collect_root_manifest_file(
    project_root: &Path,
    name: &str,
    out: &mut TreeWalkOutput,
) {
    let candidate = project_root.join(name);
    let Ok(lmeta) = fs::symlink_metadata(&candidate) else {
        return;
    };
    if lmeta.file_type().is_symlink() {
        let target_str = fs::read_link(&candidate)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|e| format!("<unreadable:{e}>"));
        match fs::metadata(&candidate) {
            Ok(rmeta) if rmeta.is_file() => {
                out.symlink_entries
                    .push((name.to_string(), format!("file:{target_str}")));
                out.files.push((name.to_string(), candidate));
            }
            _ => {
                out.symlink_entries
                    .push((name.to_string(), format!("unresolved:{target_str}")));
                out.uncacheable = true;
            }
        }
    } else if lmeta.is_file() {
        out.files.push((name.to_string(), candidate));
    }
}

pub fn hash_python_inputs(
    project_root: &Path,
    runtime_version: &str,
    target: &str,
    max_steps: u64,
    timeout_virtual_ns: u64,
    extra_args: &[String],
) -> Result<String> {
    hash_python_inputs_with_host(
        project_root,
        runtime_version,
        target,
        max_steps,
        timeout_virtual_ns,
        extra_args,
        DEFAULT_VIRTUAL_CPUS,
        DEFAULT_TIMEZONE,
        DEFAULT_LOCALE,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn hash_python_inputs_with_host(
    project_root: &Path,
    runtime_version: &str,
    target: &str,
    max_steps: u64,
    timeout_virtual_ns: u64,
    extra_args: &[String],
    virtual_cpus: u32,
    timezone: &str,
    locale: &str,
) -> Result<String> {
    hash_python_inputs_with_config(
        project_root,
        runtime_version,
        target,
        max_steps,
        timeout_virtual_ns,
        extra_args,
        virtual_cpus,
        timezone,
        locale,
        &PerturbationConfig::default(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn hash_python_inputs_with_config(
    project_root: &Path,
    runtime_version: &str,
    target: &str,
    max_steps: u64,
    timeout_virtual_ns: u64,
    extra_args: &[String],
    virtual_cpus: u32,
    timezone: &str,
    locale: &str,
    perturbations: &PerturbationConfig,
) -> Result<String> {
    hash_python_inputs_with_workspace(
        project_root,
        &[],
        runtime_version,
        target,
        max_steps,
        timeout_virtual_ns,
        extra_args,
        virtual_cpus,
        timezone,
        locale,
        perturbations,
    )
}

fn split_nodeid_parts(target: &str) -> (&str, Option<&str>) {
    let mut depth = 0usize;
    let bytes = target.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'[' => {
                depth += 1;
                i += 1;
            }
            b']' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b':' if depth == 0 && bytes.get(i + 1) == Some(&b':') => {
                return (&target[..i], Some(&target[i + 2..]));
            }
            _ => {
                i += 1;
            }
        }
    }
    (target, None)
}

fn split_nodeid_file_part(target: &str) -> &str {
    split_nodeid_parts(target).0
}

fn has_unbracketed_whitespace(s: &str) -> bool {
    let mut depth = 0usize;
    for ch in s.chars() {
        match ch {
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            _ if depth == 0 && ch.is_whitespace() => return true,
            _ => {}
        }
    }
    false
}

fn split_cli_tokens_for_hash(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = input.chars();

    while let Some(c) = chars.next() {
        match quote {
            Some('\'') => {
                if c == '\'' {
                    quote = None;
                } else {
                    current.push(c);
                }
                in_token = true;
            }
            Some('"') => {
                if c == '"' {
                    quote = None;
                } else if c == '\\' {
                    if let Some(next) = chars.next() {
                        current.push(next);
                    }
                } else {
                    current.push(c);
                }
                in_token = true;
            }
            None => {
                if c.is_whitespace() {
                    if in_token {
                        tokens.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                } else if c == '\'' || c == '"' {
                    quote = Some(c);
                    in_token = true;
                } else if c == '\\' {
                    if let Some(next) = chars.next() {
                        current.push(next);
                    }
                    in_token = true;
                } else {
                    current.push(c);
                    in_token = true;
                }
            }
            _ => unreachable!(),
        }
    }
    if in_token {
        tokens.push(current);
    }
    tokens
}

fn is_python_launcher_token(token: &str) -> bool {
    let base = Path::new(token)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let lower = base.to_ascii_lowercase();
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    if stem == "python" || stem == "python3" {
        return true;
    }
    if let Some(suffix) = stem.strip_prefix("python") {
        return !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    }
    false
}

fn flag_takes_separate_value_for_hash(flag: &str) -> bool {
    matches!(
        flag,
        "-k" | "-m"
            | "-c"
            | "-o"
            | "-W"
            | "-p"
            | "-n"
            | "-t"
            | "--rootdir"
            | "--confcutdir"
            | "--maxfail"
            | "--tb"
            | "--junitxml"
            | "--junit-xml"
            | "--capture"
            | "--durations"
            | "--basetemp"
            | "--ignore"
            | "--ignore-glob"
            | "--deselect"
            | "--pattern"
            | "--start-directory"
            | "--top-level-directory"
    )
}

fn resolve_target_path(project_root: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        project_root.join(p)
    }
}

fn extract_python_target_paths(project_root: &Path, target: &str) -> Vec<PathBuf> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let tokens = split_cli_tokens_for_hash(trimmed);
    // Only take the whole-string shortcut when `trimmed` is a single token or an unquoted
    // single file path / pytest nodeid containing spaces (never when extra args follow `::`).
    let (direct_fp, direct_rest) = split_nodeid_parts(trimmed);
    let allow_single_target_shortcut = tokens.len() <= 1
        || direct_rest.is_none_or(|rest| !has_unbracketed_whitespace(rest));
    if allow_single_target_shortcut && !direct_fp.is_empty() {
        let direct_cand = resolve_target_path(project_root, direct_fp);
        if fs::symlink_metadata(&direct_cand).is_ok() {
            return vec![direct_cand];
        }
    }

    let slice: &[String] = if tokens.len() >= 2 && is_python_launcher_token(&tokens[0]) {
        &tokens[1..]
    } else {
        &tokens
    };

    let mut out = Vec::new();
    let mut i = 0usize;
    while i < slice.len() {
        let tok = slice[i].trim();
        i += 1;
        if tok.is_empty() || tok == "--" {
            continue;
        }
        if tok == "-c" {
            if let Some(cfg_val) = slice.get(i) {
                let cfg_path = resolve_target_path(project_root, cfg_val.trim());
                if fs::symlink_metadata(&cfg_path).is_ok() {
                    out.push(cfg_path);
                }
                i += 1;
            }
            continue;
        }
        if let Some(cfg_val) = tok.strip_prefix("-c=") {
            let cfg_path = resolve_target_path(project_root, cfg_val.trim());
            if fs::symlink_metadata(&cfg_path).is_ok() {
                out.push(cfg_path);
            }
            continue;
        }
        if tok.starts_with('-') {
            if !tok.contains('=') && flag_takes_separate_value_for_hash(tok) && i < slice.len() {
                i += 1;
            }
            continue;
        }
        let fp = split_nodeid_file_part(tok);
        if !fp.is_empty() {
            out.push(resolve_target_path(project_root, fp));
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub fn hash_python_inputs_with_workspace(
    project_root: &Path,
    extra_roots: &[PathBuf],
    runtime_version: &str,
    target: &str,
    max_steps: u64,
    timeout_virtual_ns: u64,
    extra_args: &[String],
    virtual_cpus: u32,
    timezone: &str,
    locale: &str,
    perturbations: &PerturbationConfig,
) -> Result<String> {
    let mut tree = TreeWalkOutput::default();
    collect_root_manifest_file(project_root, "pyproject.toml", &mut tree);
    collect_root_manifest_file(project_root, "uv.lock", &mut tree);
    collect_root_manifest_file(project_root, "pytest.ini", &mut tree);
    collect_root_manifest_file(project_root, ".pytest.ini", &mut tree);
    collect_root_manifest_file(project_root, "setup.cfg", &mut tree);
    collect_root_manifest_file(project_root, "tox.ini", &mut tree);

    let canon_project_root = fs::canonicalize(project_root).ok();
    let mut ancestors = Vec::new();
    if let Some(ref canon) = canon_project_root {
        ancestors.push(canon.clone());
    }
    let mut followed_symlinks = 0usize;
    if project_root.exists() {
        collect_tree_recursive(
            project_root,
            project_root,
            "",
            TreeWalkFilter::PythonProject,
            None,
            &mut ancestors,
            &mut followed_symlinks,
            &mut tree,
        )?;
    }

    // Collect normalized workspace/PYTHONPATH sibling roots that are outside `project_root`.
    let mut filtered_extra_roots: Vec<PathBuf> = Vec::new();
    let mut seen_extra_canon: HashSet<PathBuf> = HashSet::new();
    for root in extra_roots {
        let Ok(canon) = fs::canonicalize(root) else {
            continue;
        };
        if !canon.is_dir() {
            continue;
        }
        if let Some(ref proj_canon) = canon_project_root {
            if &canon == proj_canon || canon.starts_with(proj_canon) {
                continue;
            }
        }
        if seen_extra_canon.insert(canon.clone()) {
            filtered_extra_roots.push(canon);
        }
    }
    filtered_extra_roots.sort();

    let mut extra_tree = TreeWalkOutput::default();
    if !filtered_extra_roots.is_empty() {
        let mut seen_extra_files: HashSet<PathBuf> = HashSet::new();
        for (idx, extra_root) in filtered_extra_roots.iter().enumerate() {
            let mut sub_tree = TreeWalkOutput::default();
            let mut sub_ancestors = vec![extra_root.clone()];
            let mut sub_followed = 0usize;
            let prefix = format!("ws:{idx}:");
            collect_tree_recursive(
                extra_root,
                extra_root,
                &prefix,
                TreeWalkFilter::PythonExtraRoot,
                canon_project_root.as_deref(),
                &mut sub_ancestors,
                &mut sub_followed,
                &mut sub_tree,
            )?;
            extra_tree.uncacheable |= sub_tree.uncacheable;
            extra_tree.symlink_entries.extend(sub_tree.symlink_entries);
            for (rel, path) in sub_tree.files {
                let canon_file = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                if seen_extra_files.insert(canon_file) {
                    extra_tree.files.push((rel, path));
                }
            }
        }
    }

    // Independently resolve and hash any target file(s) / directories referenced by `target`
    // that were not already collected from `project_root` or `extra_roots` (for example,
    // external scripts outside `project_root` or non-`.py` executable script targets).
    let mut seen_hashed_canon: HashSet<PathBuf> = tree
        .files
        .iter()
        .chain(extra_tree.files.iter())
        .map(|(_, path)| fs::canonicalize(path).unwrap_or_else(|_| path.clone()))
        .collect();
    let mut covered_roots: Vec<PathBuf> = Vec::new();
    if let Some(ref proj_canon) = canon_project_root {
        covered_roots.push(proj_canon.clone());
    }
    covered_roots.extend(filtered_extra_roots.iter().cloned());
    let mut seen_target_dirs: HashSet<PathBuf> = HashSet::new();
    let mut target_tree = TreeWalkOutput::default();

    for (pos, cand) in extract_python_target_paths(project_root, target)
        .into_iter()
        .enumerate()
    {
        let Ok(lmeta) = fs::symlink_metadata(&cand) else {
            continue;
        };
        if lmeta.file_type().is_symlink() {
            let target_str = fs::read_link(&cand)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|e| format!("<unreadable:{e}>"));
            let label = format!("target:{pos}:{}", cand.to_string_lossy());
            match fs::metadata(&cand) {
                Ok(rmeta) if rmeta.is_file() => {
                    let canon = fs::canonicalize(&cand).unwrap_or_else(|_| cand.clone());
                    if seen_hashed_canon.insert(canon) {
                        target_tree
                            .symlink_entries
                            .push((label.clone(), format!("file:{target_str}")));
                        target_tree.files.push((label, cand));
                    }
                }
                Ok(rmeta) if rmeta.is_dir() => {
                    let canon = fs::canonicalize(&cand).unwrap_or_else(|_| cand.clone());
                    if covered_roots
                        .iter()
                        .all(|r| &canon != r && !canon.starts_with(r))
                        && seen_target_dirs.insert(canon.clone())
                    {
                        target_tree
                            .symlink_entries
                            .push((label, format!("dir:{target_str}")));
                        let mut sub_tree = TreeWalkOutput::default();
                        let mut sub_ancestors = vec![canon];
                        let mut sub_followed = 0usize;
                        let prefix = format!("targetdir:{pos}:");
                        collect_tree_recursive(
                            &cand,
                            &cand,
                            &prefix,
                            TreeWalkFilter::PythonProject,
                            canon_project_root.as_deref(),
                            &mut sub_ancestors,
                            &mut sub_followed,
                            &mut sub_tree,
                        )?;
                        target_tree.uncacheable |= sub_tree.uncacheable;
                        target_tree.symlink_entries.extend(sub_tree.symlink_entries);
                        for (rel, path) in sub_tree.files {
                            let canon_file =
                                fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                            if seen_hashed_canon.insert(canon_file) {
                                target_tree.files.push((rel, path));
                            }
                        }
                    }
                }
                _ => {
                    target_tree
                        .symlink_entries
                        .push((label, format!("unresolved:{target_str}")));
                    target_tree.uncacheable = true;
                }
            }
        } else if lmeta.is_file() {
            let canon = fs::canonicalize(&cand).unwrap_or_else(|_| cand.clone());
            if seen_hashed_canon.insert(canon) {
                let label = format!("target:{pos}:{}", to_posix_relative(project_root, &cand));
                target_tree.files.push((label, cand));
            }
        } else if lmeta.is_dir() {
            let canon = fs::canonicalize(&cand).unwrap_or_else(|_| cand.clone());
            if covered_roots
                .iter()
                .all(|r| &canon != r && !canon.starts_with(r))
                && seen_target_dirs.insert(canon.clone())
            {
                let mut sub_tree = TreeWalkOutput::default();
                let mut sub_ancestors = vec![canon];
                let mut sub_followed = 0usize;
                let prefix = format!("targetdir:{pos}:");
                collect_tree_recursive(
                    &cand,
                    &cand,
                    &prefix,
                    TreeWalkFilter::PythonProject,
                    canon_project_root.as_deref(),
                    &mut sub_ancestors,
                    &mut sub_followed,
                    &mut sub_tree,
                )?;
                target_tree.uncacheable |= sub_tree.uncacheable;
                target_tree.symlink_entries.extend(sub_tree.symlink_entries);
                for (rel, path) in sub_tree.files {
                    let canon_file = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                    if seen_hashed_canon.insert(canon_file) {
                        target_tree.files.push((rel, path));
                    }
                }
            }
        }
    }

    let mut files = tree.files;
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files.dedup_by(|a, b| a.0 == b.0);

    let mut extra_files = extra_tree.files;
    extra_files.sort_by(|a, b| a.0.cmp(&b.0));
    extra_files.dedup_by(|a, b| a.0 == b.0);

    let mut target_files = target_tree.files;
    target_files.sort_by(|a, b| a.0.cmp(&b.0));
    target_files.dedup_by(|a, b| a.0 == b.0);

    let mut symlink_entries = tree.symlink_entries;
    symlink_entries.extend(extra_tree.symlink_entries);
    symlink_entries.extend(target_tree.symlink_entries);
    symlink_entries.sort();
    symlink_entries.dedup();

    let uncacheable = tree.uncacheable || extra_tree.uncacheable || target_tree.uncacheable;

    let hashed_files: Result<Vec<(String, [u8; 32])>> = files
        .into_par_iter()
        .map(|(rel, path)| {
            let digest = hash_file_sha256(&path)?;
            Ok((rel, digest))
        })
        .collect();
    let hashed_files = hashed_files?;

    let hashed_extra_files: Result<Vec<(String, [u8; 32])>> = extra_files
        .into_par_iter()
        .map(|(rel, path)| {
            let digest = hash_file_sha256(&path)?;
            Ok((rel, digest))
        })
        .collect();
    let hashed_extra_files = hashed_extra_files?;

    let hashed_target_files: Result<Vec<(String, [u8; 32])>> = target_files
        .into_par_iter()
        .map(|(rel, path)| {
            let digest = hash_file_sha256(&path)?;
            Ok((rel, digest))
        })
        .collect();
    let hashed_target_files = hashed_target_files?;

    let mut hasher = Sha256::new();
    feed_common_header(
        &mut hasher,
        RuntimeKind::Python,
        runtime_version,
        target,
        max_steps,
        timeout_virtual_ns,
        virtual_cpus,
        timezone,
        locale,
    );
    for arg in extra_args {
        hasher.update(b"arg\0");
        hasher.update(arg.as_bytes());
        hasher.update(b"\0");
    }
    feed_perturbations(&mut hasher, perturbations);
    feed_executor_descriptors_file(&mut hasher, perturbations)?;
    for (rel, digest) in hashed_files {
        hasher.update(b"file\0");
        hasher.update(rel.as_bytes());
        hasher.update(b"\0");
        hasher.update(digest);
    }
    for (rel, digest) in hashed_extra_files {
        hasher.update(b"wsfile\0");
        hasher.update(rel.as_bytes());
        hasher.update(b"\0");
        hasher.update(digest);
    }
    for (rel, digest) in hashed_target_files {
        hasher.update(b"targetfile\0");
        hasher.update(rel.as_bytes());
        hasher.update(b"\0");
        hasher.update(digest);
    }
    for (rel, target_info) in symlink_entries {
        hasher.update(b"symlink\0");
        hasher.update(rel.as_bytes());
        hasher.update(b"\0");
        hasher.update(target_info.as_bytes());
        hasher.update(b"\0");
    }
    if uncacheable {
        hasher.update(b"uncacheable\0");
    }

    let digest_hex = format!("sha256:{}", hex::encode(hasher.finalize()));
    if uncacheable {
        Ok(format!("{UNCACHEABLE_INPUTS_HASH_PREFIX}{digest_hex}"))
    } else {
        Ok(digest_hex)
    }
}

fn is_java_classpath_wildcard(entry: &Path) -> bool {
    entry == Path::new("*") || entry.file_name() == Some(OsStr::new("*"))
}

fn java_classpath_wildcard_dir(entry: &Path) -> PathBuf {
    entry
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn is_java_wildcard_jar(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|ext| matches!(ext, "jar" | "JAR"))
}

pub fn hash_jvm_inputs(
    agent_jar: &Path,
    classpath_entries: &[PathBuf],
    runtime_version: &str,
    target: &str,
    max_steps: u64,
    timeout_virtual_ns: u64,
    jvm_args: &[String],
) -> Result<String> {
    hash_jvm_inputs_with_host(
        agent_jar,
        classpath_entries,
        runtime_version,
        target,
        max_steps,
        timeout_virtual_ns,
        jvm_args,
        DEFAULT_VIRTUAL_CPUS,
        DEFAULT_TIMEZONE,
        DEFAULT_LOCALE,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn hash_jvm_inputs_with_host(
    agent_jar: &Path,
    classpath_entries: &[PathBuf],
    runtime_version: &str,
    target: &str,
    max_steps: u64,
    timeout_virtual_ns: u64,
    jvm_args: &[String],
    virtual_cpus: u32,
    timezone: &str,
    locale: &str,
) -> Result<String> {
    hash_jvm_inputs_with_config(
        agent_jar,
        classpath_entries,
        runtime_version,
        target,
        max_steps,
        timeout_virtual_ns,
        jvm_args,
        virtual_cpus,
        timezone,
        locale,
        &PerturbationConfig::default(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn hash_jvm_inputs_with_config(
    agent_jar: &Path,
    classpath_entries: &[PathBuf],
    runtime_version: &str,
    target: &str,
    max_steps: u64,
    timeout_virtual_ns: u64,
    jvm_args: &[String],
    virtual_cpus: u32,
    timezone: &str,
    locale: &str,
    perturbations: &PerturbationConfig,
) -> Result<String> {
    let agent_digest = hash_file_sha256(agent_jar)
        .with_context(|| format!("failed to hash agent jar {}", agent_jar.display()))?;

    let mut items: Vec<(String, Option<PathBuf>)> = Vec::new();
    let mut symlink_entries: Vec<(String, String)> = Vec::new();
    let mut uncacheable = false;

    for (idx, entry) in classpath_entries.iter().enumerate() {
        if is_java_classpath_wildcard(entry) {
            let dir = java_classpath_wildcard_dir(entry);
            if fs::symlink_metadata(&dir).is_ok_and(|m| m.file_type().is_symlink()) {
                let target_str = fs::read_link(&dir)
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|e| format!("<unreadable:{e}>"));
                symlink_entries.push((format!("cp:{idx}:wildcard_dir"), target_str));
            }
            if !dir.is_dir() {
                items.push((
                    format!("cp:{idx}:wildcard_unexpanded:{}", entry.to_string_lossy()),
                    None,
                ));
                uncacheable = true;
                continue;
            }
            let Ok(rd) = fs::read_dir(&dir) else {
                items.push((
                    format!("cp:{idx}:wildcard_unexpanded:{}", entry.to_string_lossy()),
                    None,
                ));
                uncacheable = true;
                continue;
            };
            let mut jars: Vec<(String, PathBuf)> = Vec::new();
            for sub in rd {
                let Ok(sub) = sub else {
                    uncacheable = true;
                    continue;
                };
                let sub_path = sub.path();
                if !is_java_wildcard_jar(&sub_path) {
                    continue;
                }
                let jar_name = sub.file_name().to_string_lossy().into_owned();
                let Ok(ft) = sub.file_type() else {
                    uncacheable = true;
                    continue;
                };
                if ft.is_symlink() {
                    let target_str = fs::read_link(&sub_path)
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_else(|e| format!("<unreadable:{e}>"));
                    match fs::metadata(&sub_path) {
                        Ok(rm) if rm.is_file() => {
                            symlink_entries.push((
                                format!("cp:{idx}:wildcard_symlink:{jar_name}"),
                                format!("file:{target_str}"),
                            ));
                            jars.push((jar_name, sub_path));
                        }
                        _ => {
                            symlink_entries.push((
                                format!("cp:{idx}:wildcard_symlink:{jar_name}"),
                                format!("unresolved:{target_str}"),
                            ));
                            uncacheable = true;
                        }
                    }
                } else if ft.is_file() {
                    jars.push((jar_name, sub_path));
                }
            }
            jars.sort_by(|a, b| a.0.cmp(&b.0));
            if jars.is_empty() {
                items.push((
                    format!("cp:{idx}:wildcard_empty:{}", entry.to_string_lossy()),
                    None,
                ));
            } else {
                for (jar_name, jar_path) in jars {
                    items.push((format!("cp:{idx}:wildcard:{jar_name}"), Some(jar_path)));
                }
            }
            continue;
        }

        let lmeta = fs::symlink_metadata(entry);
        let is_entry_symlink = lmeta
            .as_ref()
            .is_ok_and(|m| m.file_type().is_symlink());
        if is_entry_symlink {
            let target_str = fs::read_link(entry)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|e| format!("<unreadable:{e}>"));
            let name = entry
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| entry.to_string_lossy().into_owned());
            match fs::metadata(entry) {
                Ok(rm) if rm.is_file() => {
                    symlink_entries.push((format!("cp:{idx}:entry:{name}"), format!("file:{target_str}")));
                    items.push((format!("cp:{idx}:file:{name}"), Some(entry.clone())));
                }
                Ok(rm) if rm.is_dir() => {
                    symlink_entries.push((format!("cp:{idx}:entry:{name}"), format!("dir:{target_str}")));
                    let mut dir_tree = TreeWalkOutput::default();
                    let mut ancestors = Vec::new();
                    if let Ok(canon) = fs::canonicalize(entry) {
                        ancestors.push(canon);
                    }
                    let mut followed = 0usize;
                    collect_tree_recursive(
                        entry,
                        entry,
                        &format!("cp:{idx}:dir:"),
                        TreeWalkFilter::AllFiles,
                        None,
                        &mut ancestors,
                        &mut followed,
                        &mut dir_tree,
                    )?;
                    uncacheable |= dir_tree.uncacheable;
                    symlink_entries.extend(dir_tree.symlink_entries);
                    dir_tree.files.sort_by(|a, b| a.0.cmp(&b.0));
                    for (label, path) in dir_tree.files {
                        items.push((label, Some(path)));
                    }
                }
                _ => {
                    symlink_entries.push((format!("cp:{idx}:entry:{name}"), format!("unresolved:{target_str}")));
                    items.push((
                        format!("cp:{idx}:broken_symlink:{}", entry.to_string_lossy()),
                        None,
                    ));
                    uncacheable = true;
                }
            }
            continue;
        }

        if entry.is_file() {
            let name = entry
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| entry.to_string_lossy().into_owned());
            items.push((format!("cp:{idx}:file:{name}"), Some(entry.clone())));
        } else if entry.is_dir() {
            let mut dir_tree = TreeWalkOutput::default();
            let mut ancestors = Vec::new();
            if let Ok(canon) = fs::canonicalize(entry) {
                ancestors.push(canon);
            }
            let mut followed = 0usize;
            collect_tree_recursive(
                entry,
                entry,
                &format!("cp:{idx}:dir:"),
                TreeWalkFilter::AllFiles,
                None,
                &mut ancestors,
                &mut followed,
                &mut dir_tree,
            )?;
            uncacheable |= dir_tree.uncacheable;
            symlink_entries.extend(dir_tree.symlink_entries);
            dir_tree.files.sort_by(|a, b| a.0.cmp(&b.0));
            for (label, path) in dir_tree.files {
                items.push((label, Some(path)));
            }
        } else {
            items.push((
                format!("cp:{idx}:missing:{}", entry.to_string_lossy()),
                None,
            ));
        }
    }

    let hashed_items: Result<Vec<(String, Option<[u8; 32]>)>> = items
        .into_par_iter()
        .map(|(label, path_opt)| match path_opt {
            Some(path) if path.is_file() => Ok((label, Some(hash_file_sha256(&path)?))),
            _ => Ok((label, None)),
        })
        .collect();
    let hashed_items = hashed_items?;

    enum JvmExternalFileHashState {
        Hashed([u8; 32]),
        Missing,
        Unreadable,
        NonFile,
    }

    let inspect_external_file = |file_path: &Path,
                                 symlink_label: String,
                                 symlink_entries: &mut Vec<(String, String)>,
                                 uncacheable: &mut bool|
     -> JvmExternalFileHashState {
        match fs::symlink_metadata(file_path) {
            Ok(lmeta) if lmeta.file_type().is_symlink() => {
                let target_str = fs::read_link(file_path)
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|e| format!("<unreadable:{e}>"));
                match fs::metadata(file_path) {
                    Ok(rm) if rm.is_file() => {
                        symlink_entries.push((symlink_label, format!("file:{target_str}")));
                        match hash_file_sha256(file_path) {
                            Ok(digest) => JvmExternalFileHashState::Hashed(digest),
                            Err(_) => {
                                *uncacheable = true;
                                JvmExternalFileHashState::Unreadable
                            }
                        }
                    }
                    _ => {
                        symlink_entries.push((symlink_label, format!("unresolved:{target_str}")));
                        *uncacheable = true;
                        JvmExternalFileHashState::Missing
                    }
                }
            }
            Ok(lmeta) if lmeta.is_file() => match hash_file_sha256(file_path) {
                Ok(digest) => JvmExternalFileHashState::Hashed(digest),
                Err(_) => {
                    *uncacheable = true;
                    JvmExternalFileHashState::Unreadable
                }
            },
            Ok(_) => {
                *uncacheable = true;
                JvmExternalFileHashState::NonFile
            }
            Err(_) => {
                *uncacheable = true;
                JvmExternalFileHashState::Missing
            }
        }
    };

    let mut jvm_argfile_entries: Vec<(usize, String, JvmExternalFileHashState)> = Vec::new();
    let mut jvm_javaagent_entries: Vec<(usize, String, JvmExternalFileHashState)> = Vec::new();
    let mut jvm_class_summary_entries: Vec<(usize, String, JvmExternalFileHashState)> = Vec::new();
    for (idx, arg) in jvm_args.iter().enumerate() {
        if let Some(argfile_path) = crate::runner::non_rewind_argfile_path(arg) {
            let path_str = argfile_path.to_string_lossy().into_owned();
            let state = inspect_external_file(
                argfile_path,
                format!("jvmarg:{idx}:argfile:{path_str}"),
                &mut symlink_entries,
                &mut uncacheable,
            );
            jvm_argfile_entries.push((idx, path_str, state));
        } else if arg.starts_with("-javaagent:") {
            let Some(jar_path) = crate::runner::javaagent_jar_path(arg) else {
                uncacheable = true;
                jvm_javaagent_entries.push((idx, String::new(), JvmExternalFileHashState::Missing));
                continue;
            };
            let path_str = jar_path.to_string_lossy().into_owned();
            let state = inspect_external_file(
                jar_path,
                format!("jvmarg:{idx}:javaagent:{path_str}"),
                &mut symlink_entries,
                &mut uncacheable,
            );
            jvm_javaagent_entries.push((idx, path_str, state));
        } else if arg.starts_with("-Drewind.classSummaryFile=") {
            let Some(summary_path) = crate::runner::class_summary_file_path(arg) else {
                uncacheable = true;
                jvm_class_summary_entries.push((
                    idx,
                    String::new(),
                    JvmExternalFileHashState::Missing,
                ));
                continue;
            };
            let path_str = summary_path.to_string_lossy().into_owned();
            let state = inspect_external_file(
                summary_path,
                format!("jvmarg:{idx}:classSummaryFile:{path_str}"),
                &mut symlink_entries,
                &mut uncacheable,
            );
            jvm_class_summary_entries.push((idx, path_str, state));
        }
    }

    symlink_entries.sort();
    symlink_entries.dedup();

    let mut hasher = Sha256::new();
    feed_common_header(
        &mut hasher,
        RuntimeKind::Jvm,
        runtime_version,
        target,
        max_steps,
        timeout_virtual_ns,
        virtual_cpus,
        timezone,
        locale,
    );
    hasher.update(b"agent\0");
    hasher.update(agent_digest);
    for arg in jvm_args {
        hasher.update(b"jvmarg\0");
        hasher.update(arg.as_bytes());
        hasher.update(b"\0");
    }
    for (tag, entries) in [
        (&b"jvmarg_argfile\0"[..], jvm_argfile_entries),
        (&b"jvmarg_javaagent\0"[..], jvm_javaagent_entries),
        (&b"jvmarg_class_summary\0"[..], jvm_class_summary_entries),
    ] {
        for (idx, path_str, state) in entries {
            hasher.update(tag);
            hasher.update((idx as u64).to_le_bytes());
            hasher.update(b"\0");
            hasher.update(path_str.as_bytes());
            hasher.update(b"\0");
            match state {
                JvmExternalFileHashState::Hashed(d) => {
                    hasher.update(b"1:");
                    hasher.update(d);
                }
                JvmExternalFileHashState::Missing => hasher.update(b"0:missing"),
                JvmExternalFileHashState::Unreadable => hasher.update(b"0:unreadable"),
                JvmExternalFileHashState::NonFile => hasher.update(b"0:nonfile"),
            }
            hasher.update(b"\0");
        }
    }
    feed_perturbations(&mut hasher, perturbations);
    feed_executor_descriptors_file(&mut hasher, perturbations)?;
    for (label, digest) in hashed_items {
        hasher.update(label.as_bytes());
        hasher.update(b"\0");
        if let Some(d) = digest {
            hasher.update(d);
        }
    }
    for (label, target_info) in symlink_entries {
        hasher.update(b"symlink\0");
        hasher.update(label.as_bytes());
        hasher.update(b"\0");
        hasher.update(target_info.as_bytes());
        hasher.update(b"\0");
    }
    if uncacheable {
        hasher.update(b"uncacheable\0");
    }

    let digest_hex = format!("sha256:{}", hex::encode(hasher.finalize()));
    if uncacheable {
        Ok(format!("{UNCACHEABLE_INPUTS_HASH_PREFIX}{digest_hex}"))
    } else {
        Ok(digest_hex)
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PythonVenvSitePackagesDigest {
    pub digest: String,
    pub uncacheable: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct VenvFileStatKey {
    len: u64,
    modified: SystemTime,
    #[cfg(unix)]
    ctime_sec: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
    #[cfg(unix)]
    ino: u64,
}

const VENV_RACY_WINDOW: Duration = Duration::from_secs(3);
const MAX_VENV_STAT_CACHE_ENTRIES: usize = 32_768;

fn racy_clean_venv_stat_key(meta: &fs::Metadata, now: SystemTime) -> Option<VenvFileStatKey> {
    let modified = meta.modified().ok()?;
    let mod_age = now.duration_since(modified).ok()?;
    if mod_age < VENV_RACY_WINDOW {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let ctime_sec = meta.ctime();
        let ctime_nsec = meta.ctime_nsec();
        if ctime_sec < 0 || ctime_nsec < 0 {
            return None;
        }
        let ctime = SystemTime::UNIX_EPOCH
            .checked_add(Duration::new(ctime_sec as u64, ctime_nsec as u32))?;
        let ctime_age = now.duration_since(ctime).ok()?;
        if ctime_age < VENV_RACY_WINDOW {
            return None;
        }
        Some(VenvFileStatKey {
            len: meta.len(),
            modified,
            ctime_sec,
            ctime_nsec,
            ino: meta.ino(),
        })
    }
    #[cfg(not(unix))]
    {
        let _ = (meta, modified);
        None
    }
}

fn hash_file_sha256_racy_clean(path: &Path) -> Result<[u8; 32]> {
    static VENV_FILE_HASH_CACHE: OnceLock<Mutex<HashMap<PathBuf, (VenvFileStatKey, [u8; 32])>>> =
        OnceLock::new();

    let cache_key = fs::metadata(path)
        .ok()
        .and_then(|meta| racy_clean_venv_stat_key(&meta, SystemTime::now()));
    if let Some(ref key) = cache_key {
        let cache = VENV_FILE_HASH_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((cached_key, digest)) = guard.get(path) {
            if cached_key == key {
                return Ok(*digest);
            }
        }
    }

    let digest = hash_file_sha256(path)?;

    if let Some(key) = cache_key {
        let cache = VENV_FILE_HASH_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= MAX_VENV_STAT_CACHE_ENTRIES && !guard.contains_key(path) {
            guard.clear();
        }
        guard.insert(path.to_path_buf(), (key, digest));
    }
    Ok(digest)
}

fn decode_file_url_path(url: &str) -> Option<PathBuf> {
    let rest = url
        .strip_prefix("file://localhost")
        .or_else(|| url.strip_prefix("file://"))?;
    let path_part = rest.split(['?', '#']).next().unwrap_or(rest);
    if path_part.is_empty() {
        return None;
    }
    let bytes = path_part.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                decoded.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    let s = String::from_utf8(decoded).ok()?;
    #[cfg(windows)]
    let s = if s.starts_with('/') && s.as_bytes().get(2) == Some(&b':') {
        s[1..].to_string()
    } else {
        s
    };
    Some(PathBuf::from(s))
}

fn is_skipped_venv_dir_name(name: &OsStr, include_venv_marker: bool) -> bool {
    let Some(s) = name.to_str() else {
        return false;
    };
    if matches!(
        s,
        "__pycache__" | ".git" | ".rewind" | ".rewind-rt" | ".pytest_cache" | ".mypy_cache" | ".ruff_cache"
    ) {
        return true;
    }
    include_venv_marker && matches!(s, ".venv" | "venv" | "node_modules" | "target" | ".tox" | ".nox")
}

fn is_skipped_venv_file(path: &Path) -> bool {
    if path.file_name().is_some_and(|n| n == OsStr::new(".DS_Store")) {
        return true;
    }
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("pyc") || ext.eq_ignore_ascii_case("pyo"))
}

fn is_editable_target_file(path: &Path) -> bool {
    if is_skipped_venv_file(path) {
        return false;
    }
    if path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| {
            matches!(
                n,
                "pyproject.toml"
                    | "setup.cfg"
                    | "setup.py"
                    | "uv.lock"
                    | "pytest.ini"
                    | ".pytest.ini"
                    | "tox.ini"
            )
        })
    {
        return true;
    }
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "py" | "pyi" | "pyx" | "pxd" | "so" | "pyd" | "dylib" | "dll" | "sl" | "pth" | "whl" | "zip" | "egg"
            )
        })
}

#[derive(Default)]
struct VenvWalkOutput {
    files: Vec<(String, PathBuf)>,
    symlink_entries: Vec<(String, String)>,
    pth_files: Vec<PathBuf>,
    egg_link_files: Vec<PathBuf>,
    direct_url_files: Vec<PathBuf>,
    uncacheable: bool,
}

#[allow(clippy::too_many_arguments)]
fn collect_venv_tree_recursive(
    root: &Path,
    dir: &Path,
    label_prefix: &str,
    editable_mode: bool,
    ancestors: &mut Vec<PathBuf>,
    followed_symlinks: &mut usize,
    out: &mut VenvWalkOutput,
) {
    let mut entries: Vec<fs::DirEntry> = match fs::read_dir(dir) {
        Ok(rd) => {
            let mut v = Vec::new();
            for item in rd {
                match item {
                    Ok(e) => v.push(e),
                    Err(_) => out.uncacheable = true,
                }
            }
            v
        }
        Err(_) => {
            out.uncacheable = true;
            return;
        }
    };
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let name = entry.file_name();
        let path = entry.path();
        let rel = to_posix_relative(root, &path);
        let labelled_rel = format!("{label_prefix}{rel}");
        let Ok(ft) = entry.file_type() else {
            out.uncacheable = true;
            continue;
        };

        let record_special_meta = |p: &Path, out: &mut VenvWalkOutput| {
            if !editable_mode {
                let ext = p.extension().and_then(|e| e.to_str());
                if ext == Some("pth") {
                    out.pth_files.push(p.to_path_buf());
                } else if ext == Some("egg-link") {
                    out.egg_link_files.push(p.to_path_buf());
                } else if p.file_name() == Some(OsStr::new("direct_url.json"))
                    && p.parent().is_some_and(|par| {
                        par.extension().and_then(|e| e.to_str()) == Some("dist-info")
                    })
                {
                    out.direct_url_files.push(p.to_path_buf());
                }
            }
        };

        if ft.is_symlink() {
            let target_str = fs::read_link(&path)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|e| format!("<unreadable:{e}>"));
            match fs::metadata(&path) {
                Ok(meta) if meta.is_file() => {
                    let include = if editable_mode {
                        is_editable_target_file(&path)
                    } else {
                        !is_skipped_venv_file(&path)
                    };
                    if include {
                        out.symlink_entries
                            .push((labelled_rel.clone(), format!("file:{target_str}")));
                        out.files.push((labelled_rel, path.clone()));
                        record_special_meta(&path, out);
                    }
                }
                Ok(meta) if meta.is_dir() => {
                    if is_skipped_venv_dir_name(&name, editable_mode) {
                        continue;
                    }
                    let Ok(canon) = fs::canonicalize(&path) else {
                        out.symlink_entries
                            .push((labelled_rel, format!("unresolved:{target_str}")));
                        out.uncacheable = true;
                        continue;
                    };
                    if ancestors.contains(&canon) {
                        out.symlink_entries
                            .push((labelled_rel, format!("cycle:{target_str}")));
                        out.uncacheable = true;
                        continue;
                    }
                    if *followed_symlinks >= MAX_SYMLINK_DIR_HOPS {
                        out.symlink_entries
                            .push((labelled_rel, format!("hop_limit:{target_str}")));
                        out.uncacheable = true;
                        continue;
                    }
                    *followed_symlinks += 1;
                    out.symlink_entries
                        .push((labelled_rel, format!("dir:{target_str}")));
                    ancestors.push(canon);
                    collect_venv_tree_recursive(
                        root,
                        &path,
                        label_prefix,
                        editable_mode,
                        ancestors,
                        followed_symlinks,
                        out,
                    );
                    ancestors.pop();
                }
                Ok(_) => {
                    out.symlink_entries
                        .push((labelled_rel, format!("special:{target_str}")));
                    out.uncacheable = true;
                }
                Err(_) => {
                    out.symlink_entries
                        .push((labelled_rel, format!("unresolved:{target_str}")));
                    out.uncacheable = true;
                }
            }
        } else if ft.is_dir() {
            if is_skipped_venv_dir_name(&name, editable_mode) {
                continue;
            }
            let pushed = match fs::canonicalize(&path) {
                Ok(canon) => {
                    ancestors.push(canon);
                    true
                }
                Err(_) => {
                    out.uncacheable = true;
                    false
                }
            };
            collect_venv_tree_recursive(
                root,
                &path,
                label_prefix,
                editable_mode,
                ancestors,
                followed_symlinks,
                out,
            );
            if pushed {
                ancestors.pop();
            }
        } else if ft.is_file() {
            let include = if editable_mode {
                is_editable_target_file(&path)
            } else {
                !is_skipped_venv_file(&path)
            };
            if include {
                out.files.push((labelled_rel, path.clone()));
                record_special_meta(&path, out);
            }
        }
    }
}

/// Fast, deterministic digest of installed `site-packages` distributions, `.pth`/`.egg-link`
/// files, `*.dist-info/{METADATA,RECORD,direct_url.json}`, and external editable install targets
/// under `venv_dir` for invalidating Python worker pass-cache fingerprints.
pub fn hash_python_venv_site_packages_digest(
    venv_dir: Option<&Path>,
    project_root: Option<&Path>,
    excluded_roots: &[PathBuf],
) -> PythonVenvSitePackagesDigest {
    let Some(venv) = venv_dir else {
        return PythonVenvSitePackagesDigest::default();
    };
    match fs::symlink_metadata(venv) {
        Ok(lmeta) if lmeta.file_type().is_symlink() => {
            if !fs::metadata(venv).is_ok_and(|m| m.is_dir()) {
                return PythonVenvSitePackagesDigest {
                    digest: "venv:broken".to_string(),
                    uncacheable: true,
                };
            }
        }
        Ok(lmeta) if lmeta.is_dir() => {}
        Ok(_) => {
            return PythonVenvSitePackagesDigest {
                digest: "venv:nondir".to_string(),
                uncacheable: true,
            };
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return PythonVenvSitePackagesDigest::default();
        }
        Err(_) => {
            return PythonVenvSitePackagesDigest {
                digest: "venv:unreadable".to_string(),
                uncacheable: true,
            };
        }
    }

    let mut out = VenvWalkOutput::default();
    let cfg_path = venv.join("pyvenv.cfg");
    match fs::symlink_metadata(&cfg_path) {
        Ok(lmeta) if lmeta.file_type().is_symlink() => {
            let target_str = fs::read_link(&cfg_path)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|e| format!("<unreadable:{e}>"));
            if fs::metadata(&cfg_path).is_ok_and(|m| m.is_file()) {
                out.symlink_entries
                    .push(("pyvenv.cfg".to_string(), format!("file:{target_str}")));
                out.files.push(("pyvenv.cfg".to_string(), cfg_path));
            } else {
                out.symlink_entries
                    .push(("pyvenv.cfg".to_string(), format!("unresolved:{target_str}")));
                out.uncacheable = true;
            }
        }
        Ok(lmeta) if lmeta.is_file() => {
            out.files.push(("pyvenv.cfg".to_string(), cfg_path));
        }
        Ok(_) => out.uncacheable = true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => out.uncacheable = true,
    }

    let mut sp_candidates: Vec<PathBuf> = Vec::new();
    for sp_name in ["site-packages", "dist-packages"] {
        sp_candidates.push(venv.join(sp_name));
    }
    for lib_name in ["lib", "lib64", "Lib"] {
        let lib_dir = venv.join(lib_name);
        for sp_name in ["site-packages", "dist-packages"] {
            sp_candidates.push(lib_dir.join(sp_name));
        }
        match fs::symlink_metadata(&lib_dir) {
            Ok(_) => match fs::read_dir(&lib_dir) {
                Ok(rd) => {
                    for entry in rd {
                        let Ok(entry) = entry else {
                            out.uncacheable = true;
                            continue;
                        };
                        let fname = entry.file_name();
                        let fname_str = fname.to_string_lossy();
                        if fname_str.starts_with("python") || fname_str.starts_with("pypy") {
                            for sp_name in ["site-packages", "dist-packages"] {
                                sp_candidates.push(entry.path().join(sp_name));
                            }
                        }
                    }
                }
                Err(_) => out.uncacheable = true,
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => out.uncacheable = true,
        }
    }

    let mut seen_sp: HashSet<PathBuf> = HashSet::new();
    let mut sp_roots: Vec<PathBuf> = Vec::new();
    for cand in sp_candidates {
        let lmeta = match fs::symlink_metadata(&cand) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                out.uncacheable = true;
                continue;
            }
        };
        if lmeta.file_type().is_symlink() {
            let target_str = fs::read_link(&cand)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|e| format!("<unreadable:{e}>"));
            if !fs::metadata(&cand).is_ok_and(|m| m.is_dir()) {
                out.symlink_entries.push((
                    format!("sp_root:{}", cand.to_string_lossy()),
                    format!("unresolved:{target_str}"),
                ));
                out.uncacheable = true;
                continue;
            }
            out.symlink_entries.push((
                format!("sp_root:{}", cand.to_string_lossy()),
                format!("dir:{target_str}"),
            ));
        } else if !lmeta.is_dir() {
            out.uncacheable = true;
            continue;
        }
        match fs::canonicalize(&cand) {
            Ok(canon) if seen_sp.insert(canon.clone()) => sp_roots.push(canon),
            Ok(_) => {}
            Err(_) => out.uncacheable = true,
        }
    }
    sp_roots.sort();

    if sp_roots.is_empty() && out.files.is_empty() && out.symlink_entries.is_empty() && !out.uncacheable {
        return PythonVenvSitePackagesDigest::default();
    }

    let mut sp_root_for_meta: Vec<(PathBuf, PathBuf)> = Vec::new();
    for (idx, sp_root) in sp_roots.iter().enumerate() {
        let before_pth = out.pth_files.len();
        let before_egg = out.egg_link_files.len();
        let mut ancestors = vec![sp_root.clone()];
        let mut followed = 0usize;
        collect_venv_tree_recursive(
            sp_root,
            sp_root,
            &format!("sp:{idx}:"),
            false,
            &mut ancestors,
            &mut followed,
            &mut out,
        );
        for p in &out.pth_files[before_pth..] {
            sp_root_for_meta.push((sp_root.clone(), p.clone()));
        }
        for p in &out.egg_link_files[before_egg..] {
            sp_root_for_meta.push((sp_root.clone(), p.clone()));
        }
    }

    // Collect editable install targets from `.pth`, `.egg-link`, and `*.dist-info/direct_url.json`.
    let mut raw_editable_targets: Vec<PathBuf> = Vec::new();
    for (sp_root, pth_path) in &sp_root_for_meta {
        let Ok(text) = fs::read_to_string(pth_path) else {
            continue;
        };
        let is_egg_link = pth_path.extension().and_then(|e| e.to_str()) == Some("egg-link");
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if !is_egg_link && (trimmed.starts_with("import ") || trimmed.starts_with("import\t")) {
                continue;
            }
            let p = Path::new(trimmed);
            raw_editable_targets.push(if p.is_relative() {
                sp_root.join(p)
            } else {
                p.to_path_buf()
            });
            if is_egg_link {
                break;
            }
        }
    }
    for direct_url_path in &out.direct_url_files {
        let Ok(text) = fs::read_to_string(direct_url_path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let is_editable = val
            .get("dir_info")
            .and_then(|d| d.get("editable"))
            .and_then(|e| e.as_bool())
            .unwrap_or(false);
        if is_editable {
            if let Some(url_str) = val.get("url").and_then(|u| u.as_str()) {
                if let Some(path) = decode_file_url_path(url_str) {
                    raw_editable_targets.push(path);
                }
            }
        }
    }

    let proj_canon = project_root.and_then(|p| fs::canonicalize(p).ok());
    let mut covered_roots: Vec<PathBuf> = Vec::new();
    if let Some(ref p) = proj_canon {
        covered_roots.push(p.clone());
    }
    covered_roots.extend(sp_roots.iter().cloned());
    for ex in excluded_roots {
        if let Ok(c) = fs::canonicalize(ex) {
            if !covered_roots.contains(&c) {
                covered_roots.push(c);
            }
        }
    }

    let mut seen_editable_dirs: HashSet<PathBuf> = HashSet::new();
    let mut editable_dirs: Vec<PathBuf> = Vec::new();
    let mut seen_editable_files: HashSet<PathBuf> = HashSet::new();
    let mut editable_files: Vec<(String, PathBuf)> = Vec::new();

    for target in raw_editable_targets {
        let lmeta = match fs::symlink_metadata(&target) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                out.uncacheable = true;
                continue;
            }
        };
        if lmeta.file_type().is_symlink() {
            let target_str = fs::read_link(&target)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|e| format!("<unreadable:{e}>"));
            let label = format!("ed_link:{}", target.to_string_lossy());
            match fs::metadata(&target) {
                Ok(rm) if rm.is_dir() => match fs::canonicalize(&target) {
                    Ok(canon) => {
                        if covered_roots
                            .iter()
                            .all(|r| &canon != r && !canon.starts_with(r))
                            && seen_editable_dirs.insert(canon.clone())
                        {
                            out.symlink_entries.push((label, format!("dir:{target_str}")));
                            editable_dirs.push(canon);
                        }
                    }
                    Err(_) => {
                        out.symlink_entries
                            .push((label, format!("unresolved:{target_str}")));
                        out.uncacheable = true;
                    }
                },
                Ok(rm) if rm.is_file() => match fs::canonicalize(&target) {
                    Ok(canon) => {
                        if covered_roots
                            .iter()
                            .all(|r| &canon != r && !canon.starts_with(r))
                            && seen_editable_files.insert(canon.clone())
                        {
                            out.symlink_entries
                                .push((label.clone(), format!("file:{target_str}")));
                            editable_files.push((label, canon));
                        }
                    }
                    Err(_) => out.uncacheable = true,
                },
                _ => {
                    out.symlink_entries
                        .push((label, format!("unresolved:{target_str}")));
                    out.uncacheable = true;
                }
            }
        } else if lmeta.is_dir() {
            match fs::canonicalize(&target) {
                Ok(canon) => {
                    if covered_roots
                        .iter()
                        .all(|r| &canon != r && !canon.starts_with(r))
                        && seen_editable_dirs.insert(canon.clone())
                    {
                        editable_dirs.push(canon);
                    }
                }
                Err(_) => out.uncacheable = true,
            }
        } else if lmeta.is_file() {
            match fs::canonicalize(&target) {
                Ok(canon) => {
                    if covered_roots
                        .iter()
                        .all(|r| &canon != r && !canon.starts_with(r))
                        && seen_editable_files.insert(canon.clone())
                    {
                        editable_files.push((
                            format!("ed_file:{}", target.to_string_lossy()),
                            canon,
                        ));
                    }
                }
                Err(_) => out.uncacheable = true,
            }
        }
    }

    editable_dirs.sort();
    for (idx, ed_root) in editable_dirs.iter().enumerate() {
        let mut ancestors = vec![ed_root.clone()];
        let mut followed = 0usize;
        collect_venv_tree_recursive(
            ed_root,
            ed_root,
            &format!("ed:{idx}:"),
            true,
            &mut ancestors,
            &mut followed,
            &mut out,
        );
    }
    out.files.extend(editable_files);

    let mut files = out.files;
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files.dedup_by(|a, b| a.0 == b.0);

    let mut symlink_entries = out.symlink_entries;
    symlink_entries.sort();
    symlink_entries.dedup();

    let hashed_files: Vec<(String, Option<[u8; 32]>)> = files
        .into_par_iter()
        .map(|(label, path)| match hash_file_sha256_racy_clean(&path) {
            Ok(d) => (label, Some(d)),
            Err(_) => (label, None),
        })
        .collect();

    let mut uncacheable = out.uncacheable;
    let mut hasher = Sha256::new();
    hasher.update(b"rewind-py-venv-v1\0");
    for sp in &sp_roots {
        hasher.update(b"sp_root\0");
        hasher.update(sp.to_string_lossy().as_bytes());
        hasher.update(b"\0");
    }
    for ed in &editable_dirs {
        hasher.update(b"ed_root\0");
        hasher.update(ed.to_string_lossy().as_bytes());
        hasher.update(b"\0");
    }
    for (label, digest_opt) in hashed_files {
        hasher.update(b"f\0");
        hasher.update(label.as_bytes());
        hasher.update(b"\0");
        if let Some(d) = digest_opt {
            hasher.update(b"1:");
            hasher.update(d);
        } else {
            uncacheable = true;
            hasher.update(b"0:unreadable");
        }
        hasher.update(b"\0");
    }
    for (label, info) in symlink_entries {
        hasher.update(b"s\0");
        hasher.update(label.as_bytes());
        hasher.update(b"\0");
        hasher.update(info.as_bytes());
        hasher.update(b"\0");
    }
    if uncacheable {
        hasher.update(b"uncacheable\0");
    }

    PythonVenvSitePackagesDigest {
        digest: format!("sha256:{}", hex::encode(hasher.finalize())),
        uncacheable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn python_inputs_hash_changes_on_uv_lock_and_source_mutation_and_ignores_venv() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        fs::write(root.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        fs::write(root.join("uv.lock"), "version = 1\n").unwrap();
        fs::create_dir_all(root.join("tests")).unwrap();
        fs::write(root.join("tests/test_a.py"), "def test_a(): assert True\n").unwrap();
        fs::create_dir_all(root.join(".venv/lib")).unwrap();
        fs::write(root.join(".venv/lib/ignored.py"), "x = 1\n").unwrap();
        fs::create_dir_all(root.join(".rewind-rt/runs")).unwrap();
        fs::write(root.join(".rewind-rt/runs/ignored.py"), "x = 2\n").unwrap();

        let h1 = hash_python_inputs(root, "3.12.0", "tests/test_a.py", 1000, 30_000, &[]).unwrap();
        let h1_repeat =
            hash_python_inputs(root, "3.12.0", "tests/test_a.py", 1000, 30_000, &[]).unwrap();
        assert_eq!(h1, h1_repeat);

        // Excluded directories do not affect inputsHash
        fs::write(root.join(".venv/lib/ignored.py"), "x = 999\n").unwrap();
        let h_venv =
            hash_python_inputs(root, "3.12.0", "tests/test_a.py", 1000, 30_000, &[]).unwrap();
        assert_eq!(h1, h_venv);

        // Mutating uv.lock alters inputsHash
        fs::write(root.join("uv.lock"), "version = 2\n").unwrap();
        let h2 = hash_python_inputs(root, "3.12.0", "tests/test_a.py", 1000, 30_000, &[]).unwrap();
        assert_ne!(h1, h2);

        // Mutating .py alters inputsHash
        fs::write(root.join("tests/test_a.py"), "def test_a(): assert False\n").unwrap();
        let h3 = hash_python_inputs(root, "3.12.0", "tests/test_a.py", 1000, 30_000, &[]).unwrap();
        assert_ne!(h2, h3);
    }

    #[test]
    fn jvm_inputs_hash_changes_on_class_and_agent_mutation() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        let agent = root.join("rewind-agent.jar");
        let classes = root.join("classes");
        fs::create_dir_all(&classes).unwrap();
        fs::write(&agent, b"jar-bytes-1").unwrap();
        fs::write(classes.join("Counter.class"), b"class-v1").unwrap();

        let h1 = hash_jvm_inputs(
            &agent,
            std::slice::from_ref(&classes),
            "17.0.5",
            "CounterTest#test",
            1000,
            30_000,
            &[],
        )
        .unwrap();

        fs::write(classes.join("Counter.class"), b"class-v2").unwrap();
        let h2 = hash_jvm_inputs(
            &agent,
            std::slice::from_ref(&classes),
            "17.0.5",
            "CounterTest#test",
            1000,
            30_000,
            &[],
        )
        .unwrap();
        assert_ne!(h1, h2);

        fs::write(&agent, b"jar-bytes-2").unwrap();
        let h3 = hash_jvm_inputs(
            &agent,
            std::slice::from_ref(&classes),
            "17.0.5",
            "CounterTest#test",
            1000,
            30_000,
            &[],
        )
        .unwrap();
        assert_ne!(h2, h3);

        let h_cpus = hash_jvm_inputs_with_host(
            &agent,
            std::slice::from_ref(&classes),
            "17.0.5",
            "CounterTest#test",
            1000,
            30_000,
            &[],
            8,
            "UTC",
            "ROOT",
        )
        .unwrap();
        assert_ne!(h3, h_cpus);

        let h_tz = hash_jvm_inputs_with_host(
            &agent,
            std::slice::from_ref(&classes),
            "17.0.5",
            "CounterTest#test",
            1000,
            30_000,
            &[],
            4,
            "Asia/Tokyo",
            "ROOT",
        )
        .unwrap();
        assert_ne!(h3, h_tz);

        let h_loc = hash_jvm_inputs_with_host(
            &agent,
            std::slice::from_ref(&classes),
            "17.0.5",
            "CounterTest#test",
            1000,
            30_000,
            &[],
            4,
            "UTC",
            "en_US",
        )
        .unwrap();
        assert_ne!(h3, h_loc);
    }

    #[test]
    fn perturbation_config_preserves_legacy_hash_when_default_and_changes_on_each_flag() {
        use crate::fault_spec::parse_inline_fault_rule;
        use crate::schema::{ClockEpoch, UnmanagedPolicy};

        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        fs::create_dir_all(root.join("tests")).unwrap();
        fs::write(root.join("tests/test_a.py"), "def test_a(): assert True\n").unwrap();

        let py_legacy =
            hash_python_inputs(root, "3.12.0", "tests/test_a.py", 1000, 30_000, &[]).unwrap();
        let py_default_cfg = hash_python_inputs_with_config(
            root,
            "3.12.0",
            "tests/test_a.py",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &PerturbationConfig::default(),
        )
        .unwrap();
        assert_eq!(py_legacy, py_default_cfg);

        let agent = root.join("rewind-agent.jar");
        let classes = root.join("classes");
        fs::create_dir_all(&classes).unwrap();
        fs::write(&agent, b"jar-bytes").unwrap();
        fs::write(classes.join("Counter.class"), b"class-v1").unwrap();

        let jvm_legacy = hash_jvm_inputs(
            &agent,
            std::slice::from_ref(&classes),
            "17.0.5",
            "CounterTest#test",
            1000,
            30_000,
            &[],
        )
        .unwrap();
        let jvm_default_cfg = hash_jvm_inputs_with_config(
            &agent,
            std::slice::from_ref(&classes),
            "17.0.5",
            "CounterTest#test",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &PerturbationConfig::default(),
        )
        .unwrap();
        assert_eq!(jvm_legacy, jvm_default_cfg);

        let variants: Vec<(&str, PerturbationConfig)> = vec![
            (
                "clock_chaos",
                PerturbationConfig {
                    clock_chaos: true,
                    ..Default::default()
                },
            ),
            (
                "clock_epoch",
                PerturbationConfig {
                    clock_epoch: Some(ClockEpoch::Midnight),
                    ..Default::default()
                },
            ),
            (
                "listdir_shuffle",
                PerturbationConfig {
                    listdir_shuffle: true,
                    ..Default::default()
                },
            ),
            (
                "hermetic_fs",
                PerturbationConfig {
                    hermetic_fs: true,
                    ..Default::default()
                },
            ),
            (
                "fail_on_unhermetic_fs",
                PerturbationConfig {
                    fail_on_unhermetic_fs: true,
                    ..Default::default()
                },
            ),
            (
                "scrub_env",
                PerturbationConfig {
                    scrub_env: true,
                    ..Default::default()
                },
            ),
            (
                "gc_chaos",
                PerturbationConfig {
                    gc_chaos: true,
                    ..Default::default()
                },
            ),
            (
                "test_order_seed",
                PerturbationConfig {
                    test_order_seed: Some(0),
                    ..Default::default()
                },
            ),
            (
                "check_state_leak",
                PerturbationConfig {
                    check_state_leak: true,
                    ..Default::default()
                },
            ),
            (
                "detect_subprocess",
                PerturbationConfig {
                    detect_subprocess: true,
                    ..Default::default()
                },
            ),
            (
                "detect_lock_cycles",
                PerturbationConfig {
                    detect_lock_cycles: true,
                    ..Default::default()
                },
            ),
            (
                "detect_races",
                PerturbationConfig {
                    detect_races: true,
                    ..Default::default()
                },
            ),
            (
                "check_resource_leaks",
                PerturbationConfig {
                    check_resource_leaks: true,
                    ..Default::default()
                },
            ),
            (
                "cancel_chaos",
                PerturbationConfig {
                    cancel_chaos: true,
                    ..Default::default()
                },
            ),
            (
                "seed_entropy",
                PerturbationConfig {
                    seed_entropy: true,
                    ..Default::default()
                },
            ),
            (
                "spurious_wakeups",
                PerturbationConfig {
                    spurious_wakeups: true,
                    ..Default::default()
                },
            ),
            (
                "stale_reads",
                PerturbationConfig {
                    stale_reads: true,
                    ..Default::default()
                },
            ),
            (
                "timeout_chaos",
                PerturbationConfig {
                    timeout_chaos: true,
                    ..Default::default()
                },
            ),
            (
                "interrupt_chaos",
                PerturbationConfig {
                    interrupt_chaos: true,
                    ..Default::default()
                },
            ),
            (
                "collection_shuffle",
                PerturbationConfig {
                    collection_shuffle: true,
                    ..Default::default()
                },
            ),
            (
                "check_static_mutation",
                PerturbationConfig {
                    check_static_mutation: true,
                    ..Default::default()
                },
            ),
            (
                "detect_port_leaks",
                PerturbationConfig {
                    detect_port_leaks: true,
                    ..Default::default()
                },
            ),
            (
                "detect_check_then_act",
                PerturbationConfig {
                    detect_check_then_act: true,
                    ..Default::default()
                },
            ),
            (
                "detect_fragile_asserts",
                PerturbationConfig {
                    detect_fragile_asserts: true,
                    ..Default::default()
                },
            ),
            (
                "shuffle_classpath",
                PerturbationConfig {
                    shuffle_classpath: true,
                    ..Default::default()
                },
            ),
            (
                "step_cost_ns",
                PerturbationConfig {
                    step_cost_ns: Some(0),
                    ..Default::default()
                },
            ),
            (
                "step_cost_ns_nonzero",
                PerturbationConfig {
                    step_cost_ns: Some(1_000_000),
                    ..Default::default()
                },
            ),
            (
                "sleep_jitter_pct",
                PerturbationConfig {
                    sleep_jitter_pct: Some(0),
                    ..Default::default()
                },
            ),
            (
                "sleep_jitter_pct_nonzero",
                PerturbationConfig {
                    sleep_jitter_pct: Some(25),
                    ..Default::default()
                },
            ),
            (
                "fail_on_unmanaged",
                PerturbationConfig {
                    fail_on_unmanaged: true,
                    ..Default::default()
                },
            ),
            (
                "unmanaged_policy_adopt",
                PerturbationConfig {
                    unmanaged_policy: Some(UnmanagedPolicy::Adopt),
                    ..Default::default()
                },
            ),
            (
                "unmanaged_policy_ignore",
                PerturbationConfig {
                    unmanaged_policy: Some(UnmanagedPolicy::Ignore),
                    ..Default::default()
                },
            ),
            (
                "executor_descriptors",
                PerturbationConfig {
                    executor_descriptors: Some("nonexistent-executors.json".to_string()),
                    ..Default::default()
                },
            ),
            (
                "queue_delay_max_ms_zero",
                PerturbationConfig {
                    queue_delay_max_ms: Some(0),
                    ..Default::default()
                },
            ),
            (
                "queue_delay_max_ms_nonzero",
                PerturbationConfig {
                    queue_delay_max_ms: Some(250),
                    ..Default::default()
                },
            ),
            (
                "fault_specs",
                PerturbationConfig {
                    fault_specs: vec![parse_inline_fault_rule(
                        "http:api.example.com:/v1/orders:1=stream_reset",
                    )
                    .unwrap()],
                    ..Default::default()
                },
            ),
            (
                "sleep_scale_starve",
                PerturbationConfig {
                    sleep_scale_factor: Some("starve".to_string()),
                    ..Default::default()
                },
            ),
            (
                "sleep_scale_starve_site",
                PerturbationConfig {
                    sleep_scale_factor: Some("starve".to_string()),
                    sleep_scale_site: Some("A.java:3".to_string()),
                    ..Default::default()
                },
            ),
        ];

        let mut seen_py = std::collections::HashSet::from([py_default_cfg]);
        let mut seen_jvm = std::collections::HashSet::from([jvm_default_cfg]);

        for (label, cfg) in variants {
            let hp = hash_python_inputs_with_config(
                root,
                "3.12.0",
                "tests/test_a.py",
                1000,
                30_000,
                &[],
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &cfg,
            )
            .unwrap();
            assert!(
                seen_py.insert(hp),
                "python inputsHash collision or unchanged for {label}"
            );

            let hj = hash_jvm_inputs_with_config(
                &agent,
                std::slice::from_ref(&classes),
                "17.0.5",
                "CounterTest#test",
                1000,
                30_000,
                &[],
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &cfg,
            )
            .unwrap();
            assert!(
                seen_jvm.insert(hj),
                "jvm inputsHash collision or unchanged for {label}"
            );
        }

        // Verify v1-only and v2-only configs match direct perturbations-v1 / perturbations-v2
        // hashing without appending perturbations-v3.
        let v1_only = PerturbationConfig {
            clock_chaos: true,
            clock_epoch: Some(ClockEpoch::Midnight),
            test_order_seed: Some(7),
            ..Default::default()
        };
        let mut actual_v1 = Sha256::new();
        feed_perturbations(&mut actual_v1, &v1_only);
        let mut expected_v1 = Sha256::new();
        expected_v1.update(b"perturbations-v1\0\x01\01:midnight\0\x00\0\x00\0\x00\0\x00\0\x00\01:");
        expected_v1.update(7u64.to_le_bytes());
        expected_v1.update(b"\0\x00\0\x00\0");
        assert_eq!(actual_v1.finalize(), expected_v1.finalize());

        let v2_only = PerturbationConfig {
            detect_lock_cycles: true,
            seed_entropy: true,
            ..Default::default()
        };
        let mut actual_v2 = Sha256::new();
        feed_perturbations(&mut actual_v2, &v2_only);
        let mut expected_v2 = Sha256::new();
        expected_v2.update(
            b"perturbations-v1\0\x00\00\0\x00\0\x00\0\x00\0\x00\0\x00\00\0\x00\0\x00\0\
              perturbations-v2\0\x01\0\x00\0\x00\0\x00\0\x01\0",
        );
        assert_eq!(actual_v2.finalize(), expected_v2.finalize());

        // Verify v3-only config does not append perturbations-v4.
        let v3_only = PerturbationConfig {
            spurious_wakeups: true,
            interrupt_chaos: true,
            ..Default::default()
        };
        let mut actual_v3 = Sha256::new();
        feed_perturbations(&mut actual_v3, &v3_only);
        let mut expected_v3 = Sha256::new();
        expected_v3.update(
            b"perturbations-v1\0\x00\00\0\x00\0\x00\0\x00\0\x00\0\x00\00\0\x00\0\x00\0\
              perturbations-v3\0\x01\0\x00\0\x00\0\x01\0",
        );
        assert_eq!(actual_v3.finalize(), expected_v3.finalize());

        // Verify v5-only config does not append perturbations-v6.
        let v5_only = PerturbationConfig {
            fail_on_unmanaged: true,
            ..Default::default()
        };
        let mut actual_v5 = Sha256::new();
        feed_perturbations(&mut actual_v5, &v5_only);
        let mut expected_v5 = Sha256::new();
        expected_v5.update(
            b"perturbations-v1\0\x00\00\0\x00\0\x00\0\x00\0\x00\0\x00\00\0\x00\0\x00\0\
              perturbations-v5\00\00\0\x01\0",
        );
        assert_eq!(actual_v5.finalize(), expected_v5.finalize());

        // Verify executor_descriptors file contents mutate inputsHash for both Python and JVM.
        let exec_file = root.join("executors.json");
        fs::write(&exec_file, br#"{"executors":["pool-a"]}"#).unwrap();
        let exec_cfg = PerturbationConfig {
            executor_descriptors: Some(exec_file.to_string_lossy().into_owned()),
            ..Default::default()
        };
        let py_exec_v1 = hash_python_inputs_with_config(
            root,
            "3.12.0",
            "tests/test_a.py",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &exec_cfg,
        )
        .unwrap();
        let jvm_exec_v1 = hash_jvm_inputs_with_config(
            &agent,
            std::slice::from_ref(&classes),
            "17.0.5",
            "CounterTest#test",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &exec_cfg,
        )
        .unwrap();

        fs::write(&exec_file, br#"{"executors":["pool-b"]}"#).unwrap();
        let py_exec_v2 = hash_python_inputs_with_config(
            root,
            "3.12.0",
            "tests/test_a.py",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &exec_cfg,
        )
        .unwrap();
        let jvm_exec_v2 = hash_jvm_inputs_with_config(
            &agent,
            std::slice::from_ref(&classes),
            "17.0.5",
            "CounterTest#test",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &exec_cfg,
        )
        .unwrap();

        assert_ne!(py_exec_v1, py_exec_v2);
        assert_ne!(jvm_exec_v1, jvm_exec_v2);
    }

    #[test]
    fn hash_python_inputs_with_workspace_tracks_sibling_workspace_packages() {
        let dir = tempdir().unwrap();
        let ws = dir.path();
        let app_root = ws.join("packages/app");
        let shared_root = ws.join("packages/shared");
        let unrelated = ws.join("packages/unrelated");

        fs::create_dir_all(app_root.join("tests")).unwrap();
        fs::create_dir_all(shared_root.join("src/shared")).unwrap();
        fs::create_dir_all(unrelated.join("src/unrelated")).unwrap();

        fs::write(ws.join("pyproject.toml"), "[tool.uv.workspace]\nmembers = [\"packages/*\"]\n").unwrap();
        fs::write(ws.join("uv.lock"), "version = 1\n").unwrap();
        fs::write(app_root.join("pyproject.toml"), "[project]\nname = \"app\"\n").unwrap();
        fs::write(app_root.join("tests/test_app.py"), "from shared import val\ndef test_a(): assert val() == 1\n").unwrap();
        fs::write(shared_root.join("src/shared/util.py"), "def val(): return 1\n").unwrap();
        fs::write(unrelated.join("src/unrelated/other.py"), "X = 1\n").unwrap();

        let extra_roots = vec![ws.to_path_buf(), shared_root.clone()];
        let h_no_ws = hash_python_inputs_with_config(
            &app_root,
            "3.12.0",
            "tests/test_app.py",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &PerturbationConfig::default(),
        )
        .unwrap();
        let h1 = hash_python_inputs_with_workspace(
            &app_root,
            &extra_roots,
            "3.12.0",
            "tests/test_app.py",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &PerturbationConfig::default(),
        )
        .unwrap();
        assert_ne!(h1, h_no_ws);

        // Editing sibling workspace package invalidates workspace inputsHash.
        fs::write(shared_root.join("src/shared/util.py"), "def val(): return 2\n").unwrap();
        let h2 = hash_python_inputs_with_workspace(
            &app_root,
            &extra_roots,
            "3.12.0",
            "tests/test_app.py",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &PerturbationConfig::default(),
        )
        .unwrap();
        assert_ne!(h1, h2);
        // Primary app-only hash didn't move when only shared_root changed.
        assert_eq!(
            h_no_ws,
            hash_python_inputs_with_config(
                &app_root,
                "3.12.0",
                "tests/test_app.py",
                1000,
                30_000,
                &[],
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &PerturbationConfig::default(),
            )
            .unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn python_and_jvm_inputs_hash_handles_symlinks_and_marks_broken_or_cyclic_uncacheable() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let py_proj = dir.path().join("py_proj");
        let ext = dir.path().join("external_src");
        fs::create_dir_all(py_proj.join("tests")).unwrap();
        fs::create_dir_all(&ext).unwrap();
        fs::write(ext.join("linked.py"), "X = 1\n").unwrap();
        symlink(ext.join("linked.py"), py_proj.join("tests/test_linked.py")).unwrap();

        let py_cfg = PerturbationConfig::default();
        let py_h1 = hash_python_inputs_with_config(
            &py_proj,
            "3.12.0",
            "tests/test_linked.py",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &py_cfg,
        )
        .unwrap();
        assert!(!is_uncacheable_inputs_hash(&py_h1));

        // Mutating symlink target bytes must change Python inputsHash.
        fs::write(ext.join("linked.py"), "X = 2\n").unwrap();
        let py_h2 = hash_python_inputs_with_config(
            &py_proj,
            "3.12.0",
            "tests/test_linked.py",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &py_cfg,
        )
        .unwrap();
        assert_ne!(py_h1, py_h2);

        // Broken symlink in excluded `.venv` does NOT make project uncacheable.
        fs::create_dir_all(py_proj.join(".venv")).unwrap();
        symlink(ext.join("nonexistent_venv.py"), py_proj.join(".venv/broken.py")).unwrap();
        let py_h2_venv = hash_python_inputs_with_config(
            &py_proj,
            "3.12.0",
            "tests/test_linked.py",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &py_cfg,
        )
        .unwrap();
        assert_eq!(py_h2, py_h2_venv);

        // Broken `.py` symlink inside project marks hash uncacheable.
        symlink(ext.join("missing.py"), py_proj.join("tests/dangling.py")).unwrap();
        let py_broken = hash_python_inputs_with_config(
            &py_proj,
            "3.12.0",
            "tests/test_linked.py",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &py_cfg,
        )
        .unwrap();
        assert!(is_uncacheable_inputs_hash(&py_broken));
        fs::remove_file(py_proj.join("tests/dangling.py")).unwrap();

        // Cyclic directory symlink terminates without hanging and marks uncacheable.
        symlink(&py_proj, py_proj.join("tests/loop_dir")).unwrap();
        let py_cycle = hash_python_inputs_with_config(
            &py_proj,
            "3.12.0",
            "tests/test_linked.py",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &py_cfg,
        )
        .unwrap();
        assert!(is_uncacheable_inputs_hash(&py_cycle));

        // JVM symlinked .class inside classpath dir + broken symlink.
        let agent = dir.path().join("agent.jar");
        fs::write(&agent, b"PK\x03\x04agent").unwrap();
        let cp_dir = dir.path().join("classes");
        fs::create_dir_all(&cp_dir).unwrap();
        let ext_class = ext.join("App.class");
        fs::write(&ext_class, b"\xCA\xFE\xBA\xBEv1").unwrap();
        symlink(&ext_class, cp_dir.join("App.class")).unwrap();

        let j_h1 = hash_jvm_inputs_with_config(
            &agent,
            std::slice::from_ref(&cp_dir),
            "21.0.1",
            "App#test",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &PerturbationConfig::default(),
        )
        .unwrap();
        assert!(!is_uncacheable_inputs_hash(&j_h1));

        fs::write(&ext_class, b"\xCA\xFE\xBA\xBEv2").unwrap();
        let j_h2 = hash_jvm_inputs_with_config(
            &agent,
            std::slice::from_ref(&cp_dir),
            "21.0.1",
            "App#test",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &PerturbationConfig::default(),
        )
        .unwrap();
        assert_ne!(j_h1, j_h2);

        symlink(ext.join("missing.class"), cp_dir.join("Broken.class")).unwrap();
        let j_broken = hash_jvm_inputs_with_config(
            &agent,
            std::slice::from_ref(&cp_dir),
            "21.0.1",
            "App#test",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &PerturbationConfig::default(),
        )
        .unwrap();
        assert!(is_uncacheable_inputs_hash(&j_broken));
    }

    #[test]
    fn hash_jvm_inputs_expands_classpath_wildcards_and_marks_missing_wildcard_uncacheable() {
        let dir = tempdir().unwrap();
        let agent = dir.path().join("agent.jar");
        fs::write(&agent, b"PK\x03\x04agent").unwrap();

        let lib = dir.path().join("lib");
        fs::create_dir_all(lib.join("nested")).unwrap();
        fs::write(lib.join("a.jar"), b"jar-a-v1").unwrap();
        fs::write(lib.join("b.JAR"), b"jar-b-v1").unwrap();
        fs::write(lib.join("notes.txt"), b"ignored-txt-v1").unwrap();
        fs::write(lib.join("nested/c.jar"), b"ignored-nested-jar-v1").unwrap();

        let wildcard_cp = lib.join("*");
        let h1 = hash_jvm_inputs_with_config(
            &agent,
            std::slice::from_ref(&wildcard_cp),
            "21.0.1",
            "App#test",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &PerturbationConfig::default(),
        )
        .unwrap();
        assert!(!is_uncacheable_inputs_hash(&h1));

        // Non-JAR and nested JAR files are excluded by Java wildcard classpath rules.
        fs::write(lib.join("notes.txt"), b"ignored-txt-v2").unwrap();
        fs::write(lib.join("nested/c.jar"), b"ignored-nested-jar-v2").unwrap();
        let h_ignored = hash_jvm_inputs_with_config(
            &agent,
            std::slice::from_ref(&wildcard_cp),
            "21.0.1",
            "App#test",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &PerturbationConfig::default(),
        )
        .unwrap();
        assert_eq!(h1, h_ignored);

        // Mutating `.jar` or `.JAR` or adding a new jar changes inputsHash.
        fs::write(lib.join("a.jar"), b"jar-a-v2").unwrap();
        let h2 = hash_jvm_inputs_with_config(
            &agent,
            std::slice::from_ref(&wildcard_cp),
            "21.0.1",
            "App#test",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &PerturbationConfig::default(),
        )
        .unwrap();
        assert_ne!(h1, h2);

        fs::write(lib.join("b.JAR"), b"jar-b-v2").unwrap();
        let h3 = hash_jvm_inputs_with_config(
            &agent,
            std::slice::from_ref(&wildcard_cp),
            "21.0.1",
            "App#test",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &PerturbationConfig::default(),
        )
        .unwrap();
        assert_ne!(h2, h3);

        fs::write(lib.join("added.jar"), b"jar-added").unwrap();
        let h4 = hash_jvm_inputs_with_config(
            &agent,
            std::slice::from_ref(&wildcard_cp),
            "21.0.1",
            "App#test",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &PerturbationConfig::default(),
        )
        .unwrap();
        assert_ne!(h3, h4);

        let missing_wildcard = dir.path().join("does-not-exist/*");
        let h_missing = hash_jvm_inputs_with_config(
            &agent,
            std::slice::from_ref(&missing_wildcard),
            "21.0.1",
            "App#test",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &PerturbationConfig::default(),
        )
        .unwrap();
        assert!(is_uncacheable_inputs_hash(&h_missing));
    }

    #[test]
    fn o_rust_06_hash_python_inputs_hashes_external_target_files_and_nodeids() {
        let dir = tempdir().unwrap();
        let proj = dir.path().join("proj");
        let ext = dir.path().join("outside");
        fs::create_dir_all(&proj).unwrap();
        fs::create_dir_all(ext.join("sub_suite")).unwrap();
        fs::write(proj.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();

        let ext_script = ext.join("run_external.py");
        fs::write(&ext_script, "print('v1')\n").unwrap();
        let ext_test = ext.join("test_ext.py");
        fs::write(&ext_test, "def test_it(): assert 1 == 1\n").unwrap();
        let ext_plain = ext.join("tool_script");
        fs::write(&ext_plain, "#!/usr/bin/env python3\nx = 1\n").unwrap();
        let ext_dir_py = ext.join("sub_suite/test_dir.py");
        fs::write(&ext_dir_py, "def test_d(): assert True\n").unwrap();

        let cfg = PerturbationConfig::default();
        let hash_of = |target: &str| {
            hash_python_inputs_with_workspace(
                &proj,
                &[],
                "3.12.0",
                target,
                1000,
                30_000,
                &[],
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &cfg,
            )
            .unwrap()
        };

        // 1. Absolute external script outside project_root
        let h_script_1 = hash_of(&ext_script.to_string_lossy());
        fs::write(&ext_script, "print('v2')\n").unwrap();
        let h_script_2 = hash_of(&ext_script.to_string_lossy());
        assert_ne!(h_script_1, h_script_2);

        // 2. Relative external escape (`../outside/run_external.py`)
        let h_rel_1 = hash_of("../outside/run_external.py");
        fs::write(&ext_script, "print('v3')\n").unwrap();
        let h_rel_2 = hash_of("../outside/run_external.py");
        assert_ne!(h_rel_1, h_rel_2);

        // 3. External pytest nodeid with extra args (`.../test_ext.py::test_it[a::b] -q`)
        let nodeid_target = format!("{}::test_it[a::b] -q", ext_test.display());
        let h_node_1 = hash_of(&nodeid_target);
        fs::write(&ext_test, "def test_it(): assert 1 == 2\n").unwrap();
        let h_node_2 = hash_of(&nodeid_target);
        assert_ne!(h_node_1, h_node_2);

        // 4. Extensionless external script
        let h_plain_1 = hash_of(&ext_plain.to_string_lossy());
        fs::write(&ext_plain, "#!/usr/bin/env python3\nx = 2\n").unwrap();
        let h_plain_2 = hash_of(&ext_plain.to_string_lossy());
        assert_ne!(h_plain_1, h_plain_2);

        // 5. External directory target
        let dir_target = ext.join("sub_suite").to_string_lossy().into_owned();
        let h_dir_1 = hash_of(&dir_target);
        fs::write(&ext_dir_py, "def test_d(): assert False\n").unwrap();
        let h_dir_2 = hash_of(&dir_target);
        assert_ne!(h_dir_1, h_dir_2);
    }

    #[test]
    fn o_rust_07_hash_python_inputs_includes_pytest_ini_setup_cfg_and_tox_ini() {
        let dir = tempdir().unwrap();
        let ws = dir.path();
        let proj = ws.join("app");
        fs::create_dir_all(proj.join("tests")).unwrap();
        fs::write(proj.join("pyproject.toml"), "[project]\nname = \"app\"\n").unwrap();
        fs::write(proj.join("tests/test_a.py"), "def test_a(): assert True\n").unwrap();

        let cfg = PerturbationConfig::default();
        let hash_ws = || {
            hash_python_inputs_with_workspace(
                &proj,
                std::slice::from_ref(&ws.to_path_buf()),
                "3.12.0",
                "tests/test_a.py",
                1000,
                30_000,
                &[],
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &cfg,
            )
            .unwrap()
        };

        let base = hash_ws();

        fs::write(proj.join("pytest.ini"), "[pytest]\naddopts = -q\n").unwrap();
        let with_ini = hash_ws();
        assert_ne!(base, with_ini);
        fs::write(proj.join("pytest.ini"), "[pytest]\naddopts = -v\n").unwrap();
        let edited_ini = hash_ws();
        assert_ne!(with_ini, edited_ini);

        fs::write(proj.join("setup.cfg"), "[tool:pytest]\ntestpaths = tests\n").unwrap();
        let with_cfg = hash_ws();
        assert_ne!(edited_ini, with_cfg);
        fs::write(proj.join("setup.cfg"), "[tool:pytest]\ntestpaths = unit\n").unwrap();
        let edited_cfg = hash_ws();
        assert_ne!(with_cfg, edited_cfg);

        fs::write(ws.join("tox.ini"), "[pytest]\nxfail_strict = false\n").unwrap();
        let with_tox = hash_ws();
        assert_ne!(edited_cfg, with_tox);
        fs::write(ws.join("tox.ini"), "[pytest]\nxfail_strict = true\n").unwrap();
        let edited_tox = hash_ws();
        assert_ne!(with_tox, edited_tox);

        // Nested pytest.ini inside tests/ also affects hash.
        fs::write(proj.join("tests/pytest.ini"), "[pytest]\nmarkers = slow\n").unwrap();
        let nested_ini = hash_ws();
        assert_ne!(edited_tox, nested_ini);
    }

    #[test]
    fn p_rust_01_hash_python_inputs_tracks_secondary_targets_and_trailing_c_after_nodeid() {
        let dir = tempdir().unwrap();
        let proj = dir.path().join("proj");
        let outside = dir.path().join("outside");
        fs::create_dir_all(proj.join("tests")).unwrap();
        fs::create_dir_all(proj.join("dir with spaces")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(proj.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        fs::write(
            proj.join("tests/test_a.py"),
            "def test_one(): assert True\n",
        )
        .unwrap();
        let spaced_test = proj.join("dir with spaces/test_space.py");
        fs::write(&spaced_test, "def test_s(): assert True\n").unwrap();

        let ext_test_b = outside.join("test_b.py");
        fs::write(&ext_test_b, "def test_two(): assert 1 == 1\n").unwrap();
        let ext_cfg = outside.join("custom_pytest.ini");
        fs::write(&ext_cfg, "[pytest]\naddopts = -q\n").unwrap();

        let cfg = PerturbationConfig::default();
        let hash_of = |target: &str| {
            hash_python_inputs_with_workspace(
                &proj,
                &[],
                "3.12.0",
                target,
                1000,
                30_000,
                &[],
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &cfg,
            )
            .unwrap()
        };

        // 1. Node ID followed by second external target must hash the second target.
        let multi_target = format!("tests/test_a.py::test_one {}", ext_test_b.display());
        let h_multi_1 = hash_of(&multi_target);
        fs::write(&ext_test_b, "def test_two(): assert 1 == 2\n").unwrap();
        let h_multi_2 = hash_of(&multi_target);
        assert_ne!(
            h_multi_1, h_multi_2,
            "mutating second external target after existing nodeid must invalidate inputsHash"
        );

        // 2. Node ID (including bracketed params) followed by `-c <external_ini>` and `-c=<external_ini>`.
        let trailing_c = format!(
            "tests/test_a.py::test_one[a::b] -c {}",
            ext_cfg.display()
        );
        let h_cfg_1 = hash_of(&trailing_c);
        fs::write(&ext_cfg, "[pytest]\naddopts = -v\n").unwrap();
        let h_cfg_2 = hash_of(&trailing_c);
        assert_ne!(
            h_cfg_1, h_cfg_2,
            "mutating trailing -c config after existing nodeid must invalidate inputsHash"
        );

        let trailing_c_eq = format!("tests/test_a.py::test_one -c={}", ext_cfg.display());
        let h_cfg_eq_1 = hash_of(&trailing_c_eq);
        fs::write(&ext_cfg, "[pytest]\naddopts = -x\n").unwrap();
        let h_cfg_eq_2 = hash_of(&trailing_c_eq);
        assert_ne!(h_cfg_eq_1, h_cfg_eq_2);

        // 3. Single unquoted nodeid with spaces in path and inside `[...]` still resolves via shortcut.
        let extracted_spaced =
            extract_python_target_paths(&proj, "dir with spaces/test_space.py::test_s[a b]");
        assert_eq!(extracted_spaced, vec![spaced_test]);

        // 4. Quoted nodeid with spaces followed by external target resolves both targets.
        let extracted_both = extract_python_target_paths(
            &proj,
            &format!(
                "'dir with spaces/test_space.py::test_s' {}",
                ext_test_b.display()
            ),
        );
        assert_eq!(
            extracted_both,
            vec![proj.join("dir with spaces/test_space.py"), ext_test_b]
        );
    }

    #[test]
    fn q_rust_01_hash_python_inputs_includes_dot_pytest_ini_and_nested_pyproject_toml() {
        let dir = tempdir().unwrap();
        let proj = dir.path().join("proj");
        fs::create_dir_all(proj.join("tests/nested")).unwrap();
        fs::create_dir_all(proj.join("subpkg")).unwrap();
        fs::create_dir_all(proj.join(".venv/site-packages/pkg")).unwrap();
        fs::write(proj.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        fs::write(proj.join("tests/test_a.py"), "def test_a(): assert True\n").unwrap();
        fs::write(proj.join(".venv/site-packages/pkg/pyproject.toml"), "[project]\nname=\"ignored\"\n").unwrap();
        fs::write(proj.join(".venv/site-packages/pkg/.pytest.ini"), "[pytest]\naddopts=-x\n").unwrap();

        let cfg = PerturbationConfig::default();
        let hash_proj = || {
            hash_python_inputs_with_workspace(
                &proj,
                &[],
                "3.12.0",
                "tests/test_a.py",
                1000,
                30_000,
                &[],
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &cfg,
            )
            .unwrap()
        };

        let base = hash_proj();

        // Excluded `.venv` config files must not affect hash.
        fs::write(proj.join(".venv/site-packages/pkg/pyproject.toml"), "[project]\nname=\"changed\"\n").unwrap();
        fs::write(proj.join(".venv/site-packages/pkg/.pytest.ini"), "[pytest]\naddopts=-q\n").unwrap();
        assert_eq!(base, hash_proj());

        // Root `.pytest.ini` creation and mutation must invalidate inputsHash.
        fs::write(proj.join(".pytest.ini"), "[pytest]\naddopts = -q\n").unwrap();
        let with_root_dot_ini = hash_proj();
        assert_ne!(base, with_root_dot_ini);
        fs::write(proj.join(".pytest.ini"), "[pytest]\naddopts = -v\n").unwrap();
        let edited_root_dot_ini = hash_proj();
        assert_ne!(with_root_dot_ini, edited_root_dot_ini);

        // Nested `.pytest.ini` must invalidate inputsHash.
        fs::write(proj.join("tests/nested/.pytest.ini"), "[pytest]\nmarkers = slow\n").unwrap();
        let with_nested_dot_ini = hash_proj();
        assert_ne!(edited_root_dot_ini, with_nested_dot_ini);
        fs::write(proj.join("tests/nested/.pytest.ini"), "[pytest]\nmarkers = fast\n").unwrap();
        let edited_nested_dot_ini = hash_proj();
        assert_ne!(with_nested_dot_ini, edited_nested_dot_ini);

        // Nested `pyproject.toml` inside primary `project_root` must invalidate inputsHash.
        fs::write(proj.join("subpkg/pyproject.toml"), "[tool.pytest.ini_options]\naddopts = \"-ra\"\n").unwrap();
        let with_nested_pyproject = hash_proj();
        assert_ne!(edited_nested_dot_ini, with_nested_pyproject);
        fs::write(proj.join("subpkg/pyproject.toml"), "[tool.pytest.ini_options]\naddopts = \"-x\"\n").unwrap();
        let edited_nested_pyproject = hash_proj();
        assert_ne!(with_nested_pyproject, edited_nested_pyproject);
    }

    #[test]
    fn q_rust_02_hash_jvm_inputs_hashes_non_rewind_argfile_and_marks_missing_uncacheable() {
        let dir = tempdir().unwrap();
        let agent = dir.path().join("agent.jar");
        let classes = dir.path().join("classes");
        fs::create_dir_all(&classes).unwrap();
        fs::write(&agent, b"PK\x03\x04agent").unwrap();
        fs::write(classes.join("App.class"), b"\xCA\xFE\xBA\xBE").unwrap();

        let argfile = dir.path().join("options.args");
        fs::write(&argfile, "-Xmx256m\n-Dmode=alpha\n").unwrap();
        let jvm_args = vec![format!("@{}", argfile.display())];

        let hash_with = |args: &[String]| {
            hash_jvm_inputs_with_config(
                &agent,
                std::slice::from_ref(&classes),
                "21.0.5",
                "App#test",
                1000,
                30_000,
                args,
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &PerturbationConfig::default(),
            )
            .unwrap()
        };

        let h1 = hash_with(&jvm_args);
        assert!(!is_uncacheable_inputs_hash(&h1));

        // Mutating argfile contents changes inputsHash.
        fs::write(&argfile, "-Xmx512m\n-Dmode=beta\n").unwrap();
        let h2 = hash_with(&jvm_args);
        assert!(!is_uncacheable_inputs_hash(&h2));
        assert_ne!(h1, h2);

        // Missing argfile marks inputsHash uncacheable.
        let missing_args = vec![format!("@{}", dir.path().join("missing.args").display())];
        let h_missing = hash_with(&missing_args);
        assert!(is_uncacheable_inputs_hash(&h_missing));

        // Directory passed as @argfile marks inputsHash uncacheable.
        let dir_args = vec![format!("@{}", classes.display())];
        let h_dir = hash_with(&dir_args);
        assert!(is_uncacheable_inputs_hash(&h_dir));

        // Broken symlink @argfile marks inputsHash uncacheable; valid symlink hashes target.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link_path = dir.path().join("linked.args");
            symlink(&argfile, &link_path).unwrap();
            let link_args = vec![format!("@{}", link_path.display())];
            let h_link_1 = hash_with(&link_args);
            assert!(!is_uncacheable_inputs_hash(&h_link_1));
            fs::write(&argfile, "-Xmx1g\n").unwrap();
            let h_link_2 = hash_with(&link_args);
            assert_ne!(h_link_1, h_link_2);

            let broken_link = dir.path().join("broken.args");
            symlink(dir.path().join("nonexistent.args"), &broken_link).unwrap();
            let h_broken = hash_with(&[format!("@{}", broken_link.display())]);
            assert!(is_uncacheable_inputs_hash(&h_broken));
        }

        // Only genuine readable Rewind `-cp "..."\n` argfiles are ignored by user-argfile hashing;
        // missing or user-supplied `@rewind-*.args` files must be hashed or marked uncacheable.
        let missing_rewind_arg = vec![format!(
            "@{}",
            dir.path().join("rewind-123-0-abcd000011112222.args").display()
        )];
        let h_missing_rewind = hash_with(&missing_rewind_arg);
        assert!(is_uncacheable_inputs_hash(&h_missing_rewind));

        let real_rewind_path = dir.path().join("rewind-123-0-abcd000011112222.args");
        fs::write(&real_rewind_path, "-cp \"/opt/a.jar:/opt/b.jar\"\n").unwrap();
        let h_real_rewind = hash_with(&missing_rewind_arg);
        assert!(!is_uncacheable_inputs_hash(&h_real_rewind));

        let custom_rewind_path = dir.path().join("rewind-custom.args");
        fs::write(&custom_rewind_path, "-Xmx256m\n").unwrap();
        let custom_rewind_arg = vec![format!("@{}", custom_rewind_path.display())];
        let h_custom_1 = hash_with(&custom_rewind_arg);
        assert!(!is_uncacheable_inputs_hash(&h_custom_1));
        fs::write(&custom_rewind_path, "-Xmx512m\n").unwrap();
        let h_custom_2 = hash_with(&custom_rewind_arg);
        assert_ne!(h_custom_1, h_custom_2);

        fs::write(&custom_rewind_path, "-cp \"a.jar\" -Dfoo=\"bar\"\n").unwrap();
        let h_multi_1 = hash_with(&custom_rewind_arg);
        assert!(!is_uncacheable_inputs_hash(&h_multi_1));
        fs::write(&custom_rewind_path, "-cp \"a.jar\" -Dfoo=\"baz\"\n").unwrap();
        let h_multi_2 = hash_with(&custom_rewind_arg);
        assert_ne!(h_multi_1, h_multi_2);
    }

    #[test]
    fn s_rust_02_hash_jvm_inputs_hashes_javaagent_jar_and_marks_missing_uncacheable() {
        let dir = tempdir().unwrap();
        let agent = dir.path().join("agent.jar");
        let classes = dir.path().join("classes");
        fs::create_dir_all(&classes).unwrap();
        fs::write(&agent, b"PK\x03\x04agent").unwrap();
        fs::write(classes.join("App.class"), b"\xCA\xFE\xBA\xBE").unwrap();

        let extra_agent = dir.path().join("extra-agent.jar");
        fs::write(&extra_agent, b"PK\x03\x04extra-v1").unwrap();

        let hash_with = |args: &[String]| {
            hash_jvm_inputs_with_config(
                &agent,
                std::slice::from_ref(&classes),
                "21.0.5",
                "App#test",
                1000,
                30_000,
                args,
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &PerturbationConfig::default(),
            )
            .unwrap()
        };

        let arg_with_opts = vec![format!("-javaagent:{}=mode=fast,k=v", extra_agent.display())];
        let h1 = hash_with(&arg_with_opts);
        assert!(!is_uncacheable_inputs_hash(&h1));

        // Mutating the additional -javaagent JAR bytes invalidates inputs_hash even with =opts.
        fs::write(&extra_agent, b"PK\x03\x04extra-v2").unwrap();
        let h2 = hash_with(&arg_with_opts);
        assert!(!is_uncacheable_inputs_hash(&h2));
        assert_ne!(h1, h2);

        // Changing options suffix also changes inputs_hash.
        let arg_diff_opts = vec![format!("-javaagent:{}=mode=slow,k=v", extra_agent.display())];
        let h3 = hash_with(&arg_diff_opts);
        assert_ne!(h2, h3);

        // Missing or directory or empty -javaagent JAR marks uncacheable.
        let missing = vec![format!(
            "-javaagent:{}=opt=1",
            dir.path().join("missing-agent.jar").display()
        )];
        assert!(is_uncacheable_inputs_hash(&hash_with(&missing)));
        assert!(is_uncacheable_inputs_hash(&hash_with(&[format!(
            "-javaagent:{}",
            classes.display()
        )])));
        assert!(is_uncacheable_inputs_hash(&hash_with(&["-javaagent:=opt".to_string()])));

        #[cfg(unix)]
        {
            use std::os::unix::fs::{symlink, PermissionsExt};
            let link_agent = dir.path().join("linked-agent.jar");
            symlink(&extra_agent, &link_agent).unwrap();
            let link_args = vec![format!("-javaagent:{}=opt", link_agent.display())];
            let hl1 = hash_with(&link_args);
            assert!(!is_uncacheable_inputs_hash(&hl1));
            fs::write(&extra_agent, b"PK\x03\x04extra-v3").unwrap();
            let hl2 = hash_with(&link_args);
            assert_ne!(hl1, hl2);

            let broken = dir.path().join("broken-agent.jar");
            symlink(dir.path().join("nope.jar"), &broken).unwrap();
            assert!(is_uncacheable_inputs_hash(&hash_with(&[format!(
                "-javaagent:{}",
                broken.display()
            )])));

            let locked = dir.path().join("locked-agent.jar");
            fs::write(&locked, b"PK\x03\x04locked").unwrap();
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
            if fs::read(&locked).is_err() {
                assert!(is_uncacheable_inputs_hash(&hash_with(&[format!(
                    "-javaagent:{}",
                    locked.display()
                )])));
            }
            let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o644));
        }
    }

    #[test]
    fn s_rust_01_hash_python_venv_site_packages_digest_tracks_dist_pth_editable_and_exts() {
        let dir = tempdir().unwrap();
        let proj = dir.path().join("proj");
        let venv = proj.join(".venv");
        let sp = venv.join("lib/python3.12/site-packages");
        let dist_info = sp.join("demo_pkg-1.0.0.dist-info");
        let pkg_dir = sp.join("demo_pkg");
        let editable_src = dir.path().join("editable_dep/src/edpkg");

        fs::create_dir_all(&proj).unwrap();
        fs::create_dir_all(&dist_info).unwrap();
        fs::create_dir_all(&pkg_dir).unwrap();
        fs::create_dir_all(&editable_src).unwrap();

        fs::write(venv.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
        fs::write(dist_info.join("METADATA"), "Name: demo-pkg\nVersion: 1.0.0\n").unwrap();
        fs::write(dist_info.join("RECORD"), "demo_pkg/__init__.py,sha256=abc,10\n").unwrap();
        fs::write(
            dist_info.join("direct_url.json"),
            format!(
                "{{\"dir_info\": {{\"editable\": true}}, \"url\": \"file://{}\"}}",
                dir.path().join("editable_dep").display()
            ),
        )
        .unwrap();
        fs::write(pkg_dir.join("__init__.py"), "VAL = 1\n").unwrap();
        fs::write(pkg_dir.join("_native.so"), b"ELF-v1").unwrap();
        fs::write(editable_src.join("__init__.py"), "ED = 1\n").unwrap();

        let pth_target = dir.path().join("pth_dep");
        fs::create_dir_all(&pth_target).unwrap();
        fs::write(pth_target.join("helper.py"), "H = 1\n").unwrap();
        fs::write(
            sp.join("custom.pth"),
            format!("# comment\n{}\n", pth_target.display()),
        )
        .unwrap();

        let d1 = hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[]);
        assert!(!d1.uncacheable);
        assert!(!d1.digest.is_empty());
        assert_eq!(
            d1,
            hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[])
        );

        // Runtime __pycache__/.pyc generation must NOT perturb the digest.
        fs::create_dir_all(pkg_dir.join("__pycache__")).unwrap();
        fs::write(pkg_dir.join("__pycache__/__init__.cpython-312.pyc"), b"pyc1").unwrap();
        assert_eq!(
            d1,
            hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[])
        );

        // Mutating METADATA, RECORD, .py, .so, .pth, and editable targets each change the digest.
        fs::write(dist_info.join("METADATA"), "Name: demo-pkg\nVersion: 2.0.0\n").unwrap();
        let d2 = hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[]);
        assert_ne!(d1, d2);

        fs::write(dist_info.join("RECORD"), "demo_pkg/__init__.py,sha256=def,10\n").unwrap();
        let d3 = hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[]);
        assert_ne!(d2, d3);

        // Same-length rapid mutation of installed .py and .so must still invalidate.
        fs::write(pkg_dir.join("__init__.py"), "VAL = 2\n").unwrap();
        let d4 = hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[]);
        assert_ne!(d3, d4);

        fs::write(pkg_dir.join("_native.so"), b"ELF-v2").unwrap();
        let d5 = hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[]);
        assert_ne!(d4, d5);

        fs::write(editable_src.join("__init__.py"), "ED = 2\n").unwrap();
        let d6 = hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[]);
        assert_ne!(d5, d6);

        fs::write(pth_target.join("helper.py"), "H = 2\n").unwrap();
        let d7 = hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[]);
        assert_ne!(d6, d7);

        // Broken symlink inside site-packages marks uncacheable.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(dir.path().join("nonexistent.py"), sp.join("broken.py")).unwrap();
            let d_broken = hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[]);
            assert!(d_broken.uncacheable);
        }
    }

    #[test]
    fn t_rust_01_hash_jvm_inputs_hashes_class_summary_file_and_marks_missing_uncacheable() {
        let dir = tempdir().unwrap();
        let agent = dir.path().join("agent.jar");
        let classes = dir.path().join("classes");
        fs::create_dir_all(&classes).unwrap();
        fs::write(&agent, b"PK\x03\x04agent").unwrap();
        fs::write(classes.join("App.class"), b"\xCA\xFE\xBA\xBE").unwrap();

        let summary_file = dir.path().join("summaries.bin");
        fs::write(&summary_file, b"SUMMARY-v1").unwrap();

        let hash_with = |args: &[String]| {
            hash_jvm_inputs_with_config(
                &agent,
                std::slice::from_ref(&classes),
                "21.0.5",
                "App#test",
                1000,
                30_000,
                args,
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &PerturbationConfig::default(),
            )
            .unwrap()
        };

        let arg = vec![format!("-Drewind.classSummaryFile={}", summary_file.display())];
        let h1 = hash_with(&arg);
        assert!(!is_uncacheable_inputs_hash(&h1));

        // Mutating classSummaryFile bytes must invalidate inputs_hash even with identical path.
        fs::write(&summary_file, b"SUMMARY-v2").unwrap();
        let h2 = hash_with(&arg);
        assert!(!is_uncacheable_inputs_hash(&h2));
        assert_ne!(h1, h2);

        // Missing, directory, or empty value marks uncacheable.
        assert!(is_uncacheable_inputs_hash(&hash_with(&[format!(
            "-Drewind.classSummaryFile={}",
            dir.path().join("missing-summary.bin").display()
        )])));
        assert!(is_uncacheable_inputs_hash(&hash_with(&[format!(
            "-Drewind.classSummaryFile={}",
            classes.display()
        )])));
        assert!(is_uncacheable_inputs_hash(&hash_with(&[
            "-Drewind.classSummaryFile=".to_string()
        ])));

        #[cfg(unix)]
        {
            use std::os::unix::fs::{symlink, PermissionsExt};
            let link_summary = dir.path().join("linked-summary.bin");
            symlink(&summary_file, &link_summary).unwrap();
            let link_args = vec![format!("-Drewind.classSummaryFile={}", link_summary.display())];
            let hl1 = hash_with(&link_args);
            assert!(!is_uncacheable_inputs_hash(&hl1));
            fs::write(&summary_file, b"SUMMARY-v3").unwrap();
            let hl2 = hash_with(&link_args);
            assert_ne!(hl1, hl2);

            let broken = dir.path().join("broken-summary.bin");
            symlink(dir.path().join("nope.bin"), &broken).unwrap();
            assert!(is_uncacheable_inputs_hash(&hash_with(&[format!(
                "-Drewind.classSummaryFile={}",
                broken.display()
            )])));

            let locked = dir.path().join("locked-summary.bin");
            fs::write(&locked, b"SUMMARY-LOCKED").unwrap();
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
            if fs::read(&locked).is_err() {
                assert!(is_uncacheable_inputs_hash(&hash_with(&[format!(
                    "-Drewind.classSummaryFile={}",
                    locked.display()
                )])));
            }
            let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o644));
        }
    }

    #[test]
    fn t_rust_02_hash_python_inputs_tracks_native_extensions_in_project_and_workspace() {
        let dir = tempdir().unwrap();
        let proj = dir.path().join("app");
        let ws_ext = dir.path().join("native_ws");
        let target_ext = dir.path().join("ext_suite");
        fs::create_dir_all(proj.join("pkg")).unwrap();
        fs::create_dir_all(ws_ext.join("c_mod")).unwrap();
        fs::create_dir_all(&target_ext).unwrap();

        fs::write(proj.join("pkg/__init__.py"), "VAL = 1\n").unwrap();
        fs::write(proj.join("pkg/_fast.so"), b"SO-v1").unwrap();
        fs::write(proj.join("pkg/_win.pyd"), b"PYD-v1").unwrap();
        fs::write(ws_ext.join("c_mod/_mac.dylib"), b"DYLIB-v1").unwrap();
        fs::write(ws_ext.join("c_mod/_win.dll"), b"DLL-v1").unwrap();
        fs::write(target_ext.join("test_ext.py"), "def test_ext(): pass\n").unwrap();
        fs::write(target_ext.join("_target.so"), b"TARGET-SO-v1").unwrap();

        let hash_now = || {
            hash_python_inputs_with_workspace(
                &proj,
                std::slice::from_ref(&ws_ext),
                "3.12.0",
                target_ext.to_str().unwrap(),
                1000,
                30_000,
                &[],
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &PerturbationConfig::default(),
            )
            .unwrap()
        };

        let h0 = hash_now();
        assert!(!is_uncacheable_inputs_hash(&h0));

        fs::write(proj.join("pkg/_fast.so"), b"SO-v2").unwrap();
        let h1 = hash_now();
        assert_ne!(h0, h1, "rebuilding .so in project_root must change inputs_hash");

        fs::write(proj.join("pkg/_win.pyd"), b"PYD-v2").unwrap();
        let h2 = hash_now();
        assert_ne!(h1, h2, "rebuilding .pyd in project_root must change inputs_hash");

        fs::write(ws_ext.join("c_mod/_mac.dylib"), b"DYLIB-v2").unwrap();
        let h3 = hash_now();
        assert_ne!(h2, h3, "rebuilding .dylib in workspace extra_root must change inputs_hash");

        fs::write(ws_ext.join("c_mod/_win.dll"), b"DLL-v2").unwrap();
        let h4 = hash_now();
        assert_ne!(h3, h4, "rebuilding .dll in workspace extra_root must change inputs_hash");

        fs::write(target_ext.join("_target.so"), b"TARGET-SO-v2").unwrap();
        let h5 = hash_now();
        assert_ne!(h4, h5, "rebuilding .so in external target dir must change inputs_hash");
    }
}
