use crate::schema::{
    PerturbationConfig, RuntimeKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
};
use anyhow::{Context, Result};
use rayon::prelude::*;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use walkdir::{DirEntry, WalkDir};

const PYTHON_EXCLUDED_DIRS: &[&str] = &[
    ".venv",
    ".rewind",
    ".rewind-rt",
    "__pycache__",
    ".pytest_cache",
    ".git",
    "target",
];

fn hash_file_sha256(path: &Path) -> Result<[u8; 32]> {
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

fn is_excluded_py_dir(entry: &DirEntry) -> bool {
    if !entry.file_type().is_dir() {
        return false;
    }
    let Some(name) = entry.file_name().to_str() else {
        return false;
    };
    PYTHON_EXCLUDED_DIRS.contains(&name)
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
    let mut files: Vec<(String, PathBuf)> = Vec::new();

    for name in ["pyproject.toml", "uv.lock"] {
        let candidate = project_root.join(name);
        if candidate.is_file() {
            files.push((name.to_string(), candidate));
        }
    }

    let walker = WalkDir::new(project_root)
        .into_iter()
        .filter_entry(|e| e.depth() == 0 || !is_excluded_py_dir(e));

    for entry in walker {
        let entry = entry?;
        if entry.file_type().is_file() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) == Some("py") {
                let rel = to_posix_relative(project_root, path);
                files.push((rel, path.to_path_buf()));
            }
        }
    }

    files.sort_by(|a, b| a.0.cmp(&b.0));
    files.dedup_by(|a, b| a.0 == b.0);

    let hashed_files: Result<Vec<(String, [u8; 32])>> = files
        .into_par_iter()
        .map(|(rel, path)| {
            let digest = hash_file_sha256(&path)?;
            Ok((rel, digest))
        })
        .collect();
    let hashed_files = hashed_files?;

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

    Ok(format!("sha256:{}", hex::encode(hasher.finalize())))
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

    let mut items: Vec<(String, PathBuf)> = Vec::new();
    for (idx, entry) in classpath_entries.iter().enumerate() {
        if entry.is_file() {
            let name = entry
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| entry.to_string_lossy().into_owned());
            items.push((format!("cp:{idx}:file:{name}"), entry.clone()));
        } else if entry.is_dir() {
            let mut dir_files = Vec::new();
            for sub in WalkDir::new(entry) {
                let sub = sub?;
                if sub.file_type().is_file() {
                    let rel = to_posix_relative(entry, sub.path());
                    dir_files.push((format!("cp:{idx}:dir:{rel}"), sub.path().to_path_buf()));
                }
            }
            dir_files.sort_by(|a, b| a.0.cmp(&b.0));
            items.extend(dir_files);
        } else {
            items.push((
                format!("cp:{idx}:missing:{}", entry.to_string_lossy()),
                entry.clone(),
            ));
        }
    }

    let hashed_items: Result<Vec<(String, Option<[u8; 32]>)>> = items
        .into_par_iter()
        .map(|(label, path)| {
            if path.is_file() {
                Ok((label, Some(hash_file_sha256(&path)?)))
            } else {
                Ok((label, None))
            }
        })
        .collect();
    let hashed_items = hashed_items?;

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
    feed_perturbations(&mut hasher, perturbations);
    feed_executor_descriptors_file(&mut hasher, perturbations)?;
    for (label, digest) in hashed_items {
        hasher.update(label.as_bytes());
        hasher.update(b"\0");
        if let Some(d) = digest {
            hasher.update(d);
        }
    }

    Ok(format!("sha256:{}", hex::encode(hasher.finalize())))
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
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
}
