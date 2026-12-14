use crate::events::read_and_validate_events;
use crate::schema::{CanonicalEvent, RunRecord, RunStatus, RuntimeKind, StrategyKind};
use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const DEFAULT_STORE_DIR: &str = ".rewind-rt/runs";

pub fn env_store_dir() -> Option<String> {
    std::env::var("REWIND_STORE_DIR")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn resolve_store_dir(cli_override: Option<&Path>) -> PathBuf {
    if let Some(p) = cli_override {
        return p.to_path_buf();
    }
    if let Some(trimmed) = env_store_dir() {
        return PathBuf::from(trimmed);
    }
    PathBuf::from(DEFAULT_STORE_DIR)
}

pub fn resolve_store_with_workdir(store: Option<&Path>, working_dir: Option<&Path>) -> PathBuf {
    let base = resolve_store_dir(store);
    if base.is_relative() {
        if let Some(wd) = working_dir {
            return wd.join(base);
        }
    }
    base
}

pub fn candidate_store_dirs(working_dir: Option<&Path>) -> Vec<PathBuf> {
    let base = working_dir.unwrap_or_else(|| Path::new("."));
    vec![
        base.join(".rewind-rt/runs"),
        base.join(".rewind/runs"),
        base.join("build/reports/rewind/runs"),
    ]
}

pub fn resolve_store_for_run(
    run_id: &str,
    store: Option<&Path>,
    working_dir: Option<&Path>,
) -> Result<(RunStore, RunRecord, PathBuf, PathBuf)> {
    resolve_store_for_run_with_env(run_id, store, working_dir, env_store_dir().as_deref())
}

fn resolve_store_for_run_with_env(
    run_id: &str,
    store: Option<&Path>,
    working_dir: Option<&Path>,
    env_store: Option<&str>,
) -> Result<(RunStore, RunRecord, PathBuf, PathBuf)> {
    if let Some(p) = store {
        let store_dir = if p.is_relative() {
            working_dir.map_or_else(|| p.to_path_buf(), |wd| wd.join(p))
        } else {
            p.to_path_buf()
        };
        let rs = RunStore::new(store_dir.clone());
        let (rec, run_dir) = rs.read_run_record(run_id)?;
        return Ok((rs, rec, run_dir, store_dir));
    }
    if let Some(trimmed) = env_store.map(str::trim).filter(|s| !s.is_empty()) {
        let p = Path::new(trimmed);
        let store_dir = if p.is_relative() {
            working_dir.map_or_else(|| p.to_path_buf(), |wd| wd.join(p))
        } else {
            p.to_path_buf()
        };
        let rs = RunStore::new(store_dir.clone());
        let (rec, run_dir) = rs.read_run_record(run_id)?;
        return Ok((rs, rec, run_dir, store_dir));
    }

    let candidates = candidate_store_dirs(working_dir);
    let mut matches: Vec<(RunStore, RunRecord, PathBuf, PathBuf)> = Vec::new();

    for dir in &candidates {
        if !dir.is_dir() {
            continue;
        }
        let rs = RunStore::new(dir.clone());
        if let Some((rec, run_dir)) = rs.try_read_run_record(run_id)? {
            if rec.run_id == run_id {
                return Ok((rs, rec, run_dir, dir.clone()));
            }
            matches.push((rs, rec, run_dir, dir.clone()));
        }
    }

    match matches.len() {
        1 => Ok(matches.into_iter().next().unwrap()),
        0 => {
            let searched: Vec<String> = candidates
                .iter()
                .map(|p| p.display().to_string())
                .collect();
            bail!(
                "run '{}' not found in checked stores: {}",
                run_id,
                searched.join(", ")
            )
        }
        _ => {
            let ids: Vec<String> = matches
                .iter()
                .map(|(_, rec, _, dir)| format!("{} ({})", rec.run_id, dir.display()))
                .collect();
            bail!(
                "ambiguous run ID prefix '{}' across stores; matches: {}",
                run_id,
                ids.join(", ")
            )
        }
    }
}

#[derive(Clone, Debug)]
pub struct MultiStoreLsResult {
    pub primary_store_dir: PathBuf,
    pub searched_stores: Vec<PathBuf>,
    pub runs: Vec<RunRecord>,
}

pub fn list_runs_across_stores(
    store: Option<&Path>,
    working_dir: Option<&Path>,
    status_filter: Option<RunStatus>,
    target_substr: Option<&str>,
    limit: usize,
) -> Result<MultiStoreLsResult> {
    if store.is_some() || env_store_dir().is_some() {
        let store_dir = resolve_store_with_workdir(store, working_dir);
        let rs = RunStore::new(store_dir.clone());
        let runs = rs.list_runs(status_filter, target_substr, limit)?;
        return Ok(MultiStoreLsResult {
            primary_store_dir: store_dir.clone(),
            searched_stores: vec![store_dir],
            runs,
        });
    }

    let candidates = candidate_store_dirs(working_dir);
    let existing: Vec<PathBuf> = candidates.iter().filter(|d| d.is_dir()).cloned().collect();

    if existing.is_empty() {
        let default_dir = candidates.into_iter().next().unwrap();
        return Ok(MultiStoreLsResult {
            primary_store_dir: default_dir,
            searched_stores: Vec::new(),
            runs: Vec::new(),
        });
    }

    let mut combined: Vec<(PathBuf, RunRecord)> = Vec::new();
    for dir in &existing {
        let rs = RunStore::new(dir.clone());
        for rec in rs.list_runs(status_filter, target_substr, 0)? {
            combined.push((dir.clone(), rec));
        }
    }

    combined.sort_by(|a, b| {
        b.1.started_at_utc
            .cmp(&a.1.started_at_utc)
            .then_with(|| a.1.run_id.cmp(&b.1.run_id))
    });

    if limit > 0 && combined.len() > limit {
        combined.truncate(limit);
    }

    let primary_store_dir = combined
        .first()
        .map(|(dir, _)| dir.clone())
        .unwrap_or_else(|| existing[0].clone());
    let runs = combined.into_iter().map(|(_, rec)| rec).collect();

    Ok(MultiStoreLsResult {
        primary_store_dir,
        searched_stores: existing,
        runs,
    })
}

#[derive(Clone, Debug)]
pub struct RunStore {
    root: PathBuf,
    retired_ids: Arc<Mutex<HashSet<String>>>,
}

impl RunStore {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            retired_ids: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    fn is_retired(&self, id: &str) -> bool {
        self.retired_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(id)
    }

    fn retire_id(&self, id: &str) {
        self.retired_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_string());
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn ensure_root(&self) -> Result<()> {
        fs::create_dir_all(&self.root)
            .with_context(|| format!("failed to create store directory {}", self.root.display()))
    }

    pub fn compute_base_run_id(
        runtime: RuntimeKind,
        target: &str,
        inputs_hash: &str,
        strategy: StrategyKind,
        seed: u64,
        depth: u32,
        fork_tag: &str,
    ) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"rewind-run-v1\0");
        hasher.update(runtime.to_string().as_bytes());
        hasher.update(b"\0");
        hasher.update(target.as_bytes());
        hasher.update(b"\0");
        hasher.update(inputs_hash.as_bytes());
        hasher.update(b"\0");
        hasher.update(strategy.to_string().as_bytes());
        hasher.update(b"\0");
        hasher.update(seed.to_le_bytes());
        hasher.update(b"\0");
        hasher.update(depth.to_le_bytes());
        hasher.update(b"\0");
        hasher.update(fork_tag.as_bytes());
        let digest = hasher.finalize();
        hex::encode(&digest[..8])
    }

    fn validate_id(id: &str) -> Result<()> {
        if id.is_empty() || id == "." || id.contains("..") || id.contains(['/', '\\', '\0', ':']) {
            bail!("invalid run ID");
        }
        Ok(())
    }

    /// Atomically allocate `<store>/<base_id>` or `<store>/<base_id>-2`, `-3`, ...
    pub fn allocate_run_dir(&self, base_id: &str) -> Result<(String, PathBuf)> {
        Self::validate_id(base_id)?;
        self.ensure_root()?;

        if !self.is_retired(base_id) {
            let candidate = self.root.join(base_id);
            match fs::create_dir(&candidate) {
                Ok(()) => return Ok((base_id.to_string(), candidate)),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("failed to create run directory {}", candidate.display())
                    });
                }
            }
        }

        let mut suffix = 2u64;
        loop {
            let id = format!("{base_id}-{suffix}");
            if self.is_retired(&id) {
                suffix += 1;
                continue;
            }
            let dir = self.root.join(&id);
            match fs::create_dir(&dir) {
                Ok(()) => return Ok((id, dir)),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    suffix += 1;
                }
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("failed to create run directory {}", dir.display())
                    });
                }
            }
        }
    }

    /// Like [`resolve_run`](Self::resolve_run), returning `Ok(None)` when no matching run
    /// exists in this store and propagating IO or ambiguity errors.
    pub fn try_resolve_run(&self, id_or_prefix: &str) -> Result<Option<(String, PathBuf)>> {
        Self::validate_id(id_or_prefix)?;
        match fs::symlink_metadata(&self.root) {
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("failed to access store directory {}", self.root.display())
                });
            }
        }

        let exact = self.root.join(id_or_prefix);
        let exact_is_dir = match exact.symlink_metadata() {
            Ok(m) => m.is_dir(),
            Err(e) if e.kind() == ErrorKind::NotFound => false,
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("failed to inspect run directory {}", exact.display())
                });
            }
        };
        if exact_is_dir {
            let exact_run_json = exact.join("run.json");
            let has_run_json = match exact_run_json.symlink_metadata() {
                Ok(m) => m.is_file(),
                Err(e) if e.kind() == ErrorKind::NotFound => false,
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("failed to inspect {}", exact_run_json.display())
                    });
                }
            };
            if has_run_json {
                return Ok(Some((id_or_prefix.to_string(), exact)));
            }
        }

        if id_or_prefix.len() < 4 {
            return Ok(None);
        }

        let entries = match fs::read_dir(&self.root) {
            Ok(rd) => rd,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("failed to read store directory {}", self.root.display())
                });
            }
        };

        let mut matches = Vec::new();
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if let Some(name) = entry.file_name().to_str() {
                if name.starts_with(id_or_prefix) && Self::validate_id(name).is_ok() {
                    let is_dir = entry.file_type()?.is_dir();
                    if is_dir {
                        let run_json = path.join("run.json");
                        let has_run_json = match run_json.symlink_metadata() {
                            Ok(m) => m.is_file(),
                            Err(e) if e.kind() == ErrorKind::NotFound => false,
                            Err(e) => {
                                return Err(e).with_context(|| {
                                    format!("failed to inspect {}", run_json.display())
                                });
                            }
                        };
                        if has_run_json {
                            matches.push((name.to_string(), path));
                        }
                    }
                }
            }
        }
        matches.sort_by(|a, b| a.0.cmp(&b.0));

        match matches.len() {
            0 => Ok(None),
            1 => Ok(Some(matches.into_iter().next().unwrap())),
            _ => {
                let ids: Vec<&str> = matches.iter().map(|(id, _)| id.as_str()).collect();
                bail!(
                    "ambiguous run ID prefix '{}'; matches: {}",
                    id_or_prefix,
                    ids.join(", ")
                )
            }
        }
    }

    /// Resolve exact run ID first, then unique prefix match (`>= 4` chars).
    pub fn resolve_run(&self, id_or_prefix: &str) -> Result<(String, PathBuf)> {
        if let Some(found) = self.try_resolve_run(id_or_prefix)? {
            return Ok(found);
        }
        if !self.root.exists() {
            bail!(
                "run '{}' not found (store directory {} does not exist)",
                id_or_prefix,
                self.root.display()
            );
        }
        if id_or_prefix.len() < 4 {
            bail!(
                "run '{}' not found (prefix lookup requires at least 4 characters)",
                id_or_prefix
            );
        }
        bail!(
            "run '{}' not found in {}",
            id_or_prefix,
            self.root.display()
        )
    }

    pub fn write_run_record(&self, run_dir: &Path, record: &RunRecord) -> Result<()> {
        let scrubber = crate::bazel_wrap::SecretScrubber::from_ambient_env();
        let mut sanitized = record.clone();
        sanitized.command = scrubber.scrub_argv(&record.command);
        if let Some(ref mut failure) = sanitized.failure {
            failure.message = scrubber.scrub(&failure.message);
        }
        let json = serde_json::to_string_pretty(&sanitized)?;
        use std::io::Write;
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let (tmp, mut file) = loop {
            let tmp = run_dir.join(format!(
                ".run.json.{}.{}.tmp",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::File::create_new(&tmp) {
                Ok(file) => break (tmp, file),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        };
        let result = (|| -> Result<()> {
            writeln!(file, "{json}")?;
            // tmp + rename keeps publication atomic. The device flush is only paid for
            // non-pass records: on macOS sync_all() is F_FULLFSYNC (~7 ms, serialized
            // across the device), the worker's sibling artifacts (events.jsonl,
            // schedule.bin) are never synced anyway, and passing runs are usually
            // pruned by finalize_batch_records moments later.
            if !record.status.is_pass() {
                file.sync_all()?;
            }
            drop(file);
            fs::rename(&tmp, run_dir.join("run.json"))?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(tmp);
        }
        result
    }

    /// Try to read a `RunRecord` from this store, returning `Ok(None)` only when the run is
    /// genuinely absent and propagating read/parse errors when a matching record exists.
    pub fn try_read_run_record(
        &self,
        run_id_or_prefix: &str,
    ) -> Result<Option<(RunRecord, PathBuf)>> {
        let Some((_id, dir)) = self.try_resolve_run(run_id_or_prefix)? else {
            return Ok(None);
        };
        let run_json = dir.join("run.json");
        let text = fs::read_to_string(&run_json)
            .with_context(|| format!("failed to read {}", run_json.display()))?;
        let record: RunRecord = serde_json::from_str(&text)
            .with_context(|| format!("failed to parse {}", run_json.display()))?;
        Ok(Some((record, dir)))
    }

    pub fn read_run_record(&self, run_id_or_prefix: &str) -> Result<(RunRecord, PathBuf)> {
        let (_id, dir) = self.resolve_run(run_id_or_prefix)?;
        let run_json = dir.join("run.json");
        let text = fs::read_to_string(&run_json)
            .with_context(|| format!("failed to read {}", run_json.display()))?;
        let record: RunRecord = serde_json::from_str(&text)
            .with_context(|| format!("failed to parse {}", run_json.display()))?;
        Ok((record, dir))
    }

    pub fn read_run_events(&self, run_dir: &Path) -> Result<(Vec<CanonicalEvent>, String)> {
        read_and_validate_events(&run_dir.join("events.jsonl"))
    }

    pub fn delete_run(&self, run_id: &str) -> Result<()> {
        Self::validate_id(run_id)?;
        let dir = self.root.join(run_id);
        if dir.is_symlink() {
            bail!("refusing to delete a symlink as a run directory");
        }
        if dir.exists() {
            fs::remove_dir_all(&dir)
                .with_context(|| format!("failed to remove run directory {}", dir.display()))?;
        }
        self.retire_id(run_id);
        Ok(())
    }

    // Sort by publication time before opening any records.
    fn published_runs(&self) -> Result<Vec<(std::time::SystemTime, PathBuf)>> {
        let mut runs = Vec::new();
        if self.root.exists() {
            for entry in fs::read_dir(&self.root)? {
                let entry = entry?;
                if !entry.file_type()?.is_dir() {
                    continue;
                }
                let path = entry.path().join("run.json");
                let Ok(meta) = path.symlink_metadata() else {
                    continue;
                };
                if meta.is_file() {
                    runs.push((meta.modified()?, path));
                }
            }
        }
        runs.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        Ok(runs)
    }

    pub fn prune_old_runs(&self, max_age: std::time::Duration, keep_min: usize) -> Result<usize> {
        let mut removed = 0;
        for (modified, path) in self.published_runs()?.into_iter().skip(keep_min) {
            if modified.elapsed().is_ok_and(|age| age > max_age) {
                if let Some(id) = path
                    .parent()
                    .and_then(Path::file_name)
                    .and_then(|n| n.to_str())
                {
                    self.delete_run(id)?;
                    removed += 1;
                }
            }
        }
        Ok(removed)
    }

    pub fn list_runs(
        &self,
        status_filter: Option<RunStatus>,
        target_substr: Option<&str>,
        limit: usize,
    ) -> Result<Vec<RunRecord>> {
        let mut records = Vec::new();
        for (_, run_json) in self.published_runs()? {
            let Ok(text) = fs::read_to_string(&run_json) else {
                continue;
            };
            let Ok(record) = serde_json::from_str::<RunRecord>(&text) else {
                continue;
            };
            if let Some(status) = status_filter {
                if record.status != status {
                    continue;
                }
            }
            if let Some(substr) = target_substr {
                if !record.target.contains(substr) {
                    continue;
                }
            }
            records.push(record);
            if records.len() == limit {
                break;
            }
        }
        Ok(records)
    }

    pub fn find_passing_runs_for(
        &self,
        target: &str,
        inputs_hash: &str,
        granularity: &str,
    ) -> Result<Vec<RunRecord>> {
        let all = self.list_runs(Some(RunStatus::Pass), None, 0)?;
        Ok(all
            .into_iter()
            .filter(|r| {
                r.target == target
                    && r.inputs_hash == inputs_hash
                    && r.granularity == granularity
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{
        FailureInfo, PerturbationConfig, RunStatus, RuntimeKind, StrategyKind, DEFAULT_LOCALE,
        DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
    };
    use tempfile::tempdir;

    fn dummy_record(run_id: &str, status: RunStatus) -> RunRecord {
        RunRecord {
            format_version: 1,
            run_id: run_id.to_string(),
            runtime: RuntimeKind::Python,
            runtime_version: "3.12.0".to_string(),
            target: "tests/test_a.py::test_1".to_string(),
            command: vec!["python".to_string()],
            inputs_hash: "sha256:abc".to_string(),
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 30_000_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status,
            exit_code: 0,
            steps: 10,
            virtual_time_ns: 0,
            event_count: 12,
            event_hash: "sha256:def".to_string(),
            failure: None,
            started_at_utc: "2026-12-07T00:00:00Z".to_string(),
            duration_ms: 5,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".to_string(),
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
            replayable: Some(true),
            unmanaged_threads_observed: None,
            unmanaged_thread_names: None,
            target_reached: None,
            target_name: None,
            target_entry: None,
            assertion_entry: None,
            causal_boundary_reached: None,
            valid_completion: None,
            first_blocker: None,
            fault_telemetry: None,
            perturbation_induced: None,
            perturbation_kind: None,
            signature_matched: None,
            matched_signature: None,
            perturbations: PerturbationConfig::default(),
        }
    }

    #[test]
    fn collision_suffixed_run_ids_and_prefix_resolution() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());

        let base = RunStore::compute_base_run_id(
            RuntimeKind::Python,
            "tests/test_counter.py::test_buggy",
            "sha256:1111",
            StrategyKind::Pct,
            42,
            3,
            "",
        );
        assert_eq!(base.len(), 16);

        let (id1, p1) = store.allocate_run_dir(&base).unwrap();
        let (id2, p2) = store.allocate_run_dir(&base).unwrap();
        let (id3, p3) = store.allocate_run_dir(&base).unwrap();

        assert_eq!(id1, base);
        assert_eq!(id2, format!("{base}-2"));
        assert_eq!(id3, format!("{base}-3"));
        assert!(p1.is_dir() && p2.is_dir() && p3.is_dir());

        store.write_run_record(&p1, &dummy_record(&id1, RunStatus::Pass)).unwrap();
        store.write_run_record(&p2, &dummy_record(&id2, RunStatus::Fail)).unwrap();

        // Exact lookup works even when prefixes exist
        let (resolved_exact, _) = store.resolve_run(&id1).unwrap();
        assert_eq!(resolved_exact, id1);

        // Short prefix (< 4) rejected
        assert!(store.resolve_run(&base[..3]).is_err());

        // Ambiguous prefix returns explicit ambiguity error
        let err = store.resolve_run(&base[..6]).unwrap_err().to_string();
        assert!(err.contains("ambiguous"));

        // Unique prefix works
        let (uniq_id, path) = store.allocate_run_dir("deadbeef").unwrap();
        store.allocate_run_dir("deadcrash").unwrap();
        store
            .write_run_record(&path, &dummy_record(&uniq_id, RunStatus::Pass))
            .unwrap();
        assert_eq!(uniq_id, "deadbeef");
        let (resolved_uniq, _) = store.resolve_run("dead").unwrap();
        assert_eq!(resolved_uniq, "deadbeef");
    }

    #[test]
    fn find_passing_runs_for_filters_by_granularity() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());

        let (_, p_full) = store.allocate_run_dir("passfull").unwrap();
        let mut r_full = dummy_record("passfull", RunStatus::Pass);
        r_full.granularity = "full".to_string();
        store.write_run_record(&p_full, &r_full).unwrap();

        let (_, p_sync) = store.allocate_run_dir("passsync").unwrap();
        let mut r_sync = dummy_record("passsync", RunStatus::Pass);
        r_sync.granularity = "sync".to_string();
        store.write_run_record(&p_sync, &r_sync).unwrap();

        let full_matches = store
            .find_passing_runs_for("tests/test_a.py::test_1", "sha256:abc", "full")
            .unwrap();
        assert_eq!(full_matches.len(), 1);
        assert_eq!(full_matches[0].run_id, "passfull");

        let sync_matches = store
            .find_passing_runs_for("tests/test_a.py::test_1", "sha256:abc", "sync")
            .unwrap();
        assert_eq!(sync_matches.len(), 1);
        assert_eq!(sync_matches[0].run_id, "passsync");
    }

    #[test]
    fn safe_parallel_publication_and_retention() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_owned());
        for id in ["", ".", "..", "../x", "/tmp", "a/b", "a\\b", "a\0b"] {
            assert!(store.resolve_run(id).is_err());
            assert!(store.delete_run(id).is_err());
        }
        for id in ["aaaa", "bbbb"] {
            let (_, path) = store.allocate_run_dir(id).unwrap();
            std::thread::scope(|scope| {
                for _ in 0..4 {
                    scope.spawn(|| {
                        store
                            .write_run_record(&path, &dummy_record(id, RunStatus::Pass))
                            .unwrap()
                    });
                }
            });
            assert_eq!(fs::read_dir(path).unwrap().count(), 1);
        }
        store.allocate_run_dir("crash").unwrap();
        assert_eq!(store.list_runs(None, None, 1).unwrap().len(), 1);
        assert_eq!(
            store.prune_old_runs(std::time::Duration::ZERO, 1).unwrap(),
            1
        );
        assert_eq!(store.list_runs(None, None, 0).unwrap().len(), 1);
    }

    #[test]
    fn write_run_record_roundtrips_pass_and_non_pass_without_tmp_leftovers() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_owned());
        for (id, status) in [("passrec1", RunStatus::Pass), ("failrec1", RunStatus::Fail)] {
            let (_, path) = store.allocate_run_dir(id).unwrap();
            let record = dummy_record(id, status);
            store.write_run_record(&path, &record).unwrap();
            // Overwrite once more to exercise the replace path.
            store.write_run_record(&path, &record).unwrap();
            let (loaded, _) = store.read_run_record(id).unwrap();
            assert_eq!(loaded.run_id, id);
            assert_eq!(loaded.status, status);
            let names: Vec<String> = fs::read_dir(&path)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert_eq!(names, vec!["run.json".to_string()]);
        }
    }

    #[test]
    fn write_run_record_scrubs_secrets_in_command_and_failure_message() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_owned());
        let (_, path) = store.allocate_run_dir("scrubrec1").unwrap();

        let mut record = dummy_record("scrubrec1", RunStatus::Fail);
        record.command = vec![
            "./gradlew".to_string(),
            "test".to_string(),
            "-Daws.secretAccessKey=supersecret123".to_string(),
            "-Pdb.password=hunter2".to_string(),
            "--token".to_string(),
            "my-secret-token".to_string(),
            "Bearer eyJhbGciOi.payload.sig".to_string(),
            "-Drewind.seed=42".to_string(),
        ];
        record.failure = Some(FailureInfo {
            kind: "assertion".to_string(),
            message: "failed invoking -Daws.secretAccessKey=supersecret123 -Pdb.password=hunter2 \
                      --token my-secret-token with Authorization: Bearer eyJhbGciOi.payload.sig"
                .to_string(),
            step: Some(5),
            thread: None,
            location: None,
            deadlock: None,
            divergence: None,
        });

        store.write_run_record(&path, &record).unwrap();

        let raw = fs::read_to_string(path.join("run.json")).unwrap();
        for secret in [
            "supersecret123",
            "hunter2",
            "my-secret-token",
            "eyJhbGciOi",
        ] {
            assert!(!raw.contains(secret), "run.json leaked {secret}: {raw}");
        }

        let (loaded, _) = store.read_run_record("scrubrec1").unwrap();
        assert_eq!(
            loaded.command,
            vec![
                "./gradlew",
                "test",
                "-Daws.secretAccessKey=[REDACTED]",
                "-Pdb.password=[REDACTED]",
                "--token",
                "[REDACTED]",
                "Bearer [REDACTED]",
                "-Drewind.seed=42",
            ]
        );
        let msg = &loaded.failure.as_ref().unwrap().message;
        assert!(msg.contains("-Daws.secretAccessKey=[REDACTED]"), "{msg}");
        assert!(msg.contains("-Pdb.password=[REDACTED]"), "{msg}");
        assert!(msg.contains("--token [REDACTED]"), "{msg}");
        assert!(msg.contains("Authorization: [REDACTED]"), "{msg}");
    }

    #[test]
    fn deleted_run_ids_are_not_reused_within_store() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_owned());
        let cloned = store.clone();

        let (id1, p1) = store.allocate_run_dir("probe1234").unwrap();
        assert_eq!(id1, "probe1234");
        store
            .write_run_record(&p1, &dummy_record(&id1, RunStatus::Pass))
            .unwrap();
        store.delete_run(&id1).unwrap();

        let (id2, p2) = cloned.allocate_run_dir("probe1234").unwrap();
        assert_ne!(id2, id1);
        assert_eq!(id2, "probe1234-2");
        cloned
            .write_run_record(&p2, &dummy_record(&id2, RunStatus::Fail))
            .unwrap();
        cloned.delete_run(&id2).unwrap();

        let (id3, _) = store.allocate_run_dir("probe1234").unwrap();
        assert_eq!(id3, "probe1234-3");
    }

    #[test]
    fn resolve_store_for_run_propagates_corrupt_json_and_continues_only_when_absent() {
        let work = tempdir().unwrap();
        let primary = work.path().join(".rewind-rt/runs");
        let secondary = work.path().join(".rewind/runs");
        fs::create_dir_all(&primary).unwrap();
        fs::create_dir_all(&secondary).unwrap();

        let secondary_store = RunStore::new(secondary.clone());
        let (_, sec_dir) = secondary_store.allocate_run_dir("abcd9999").unwrap();
        secondary_store
            .write_run_record(&sec_dir, &dummy_record("abcd9999", RunStatus::Pass))
            .unwrap();

        // 1. Genuinely absent in primary store -> continues to secondary store and succeeds.
        let (found_store, found_rec, _, _) =
            resolve_store_for_run_with_env("abcd9999", None, Some(work.path()), None).unwrap();
        assert_eq!(found_store.root(), secondary);
        assert_eq!(found_rec.run_id, "abcd9999");

        // 2. Corrupt JSON on exact match in primary store -> propagates parse error instead of falling through.
        let corrupt_dir = primary.join("abcd9999");
        fs::create_dir_all(&corrupt_dir).unwrap();
        fs::write(corrupt_dir.join("run.json"), "{ not valid json").unwrap();

        let err = resolve_store_for_run_with_env("abcd9999", None, Some(work.path()), None)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("failed to parse"),
            "corrupt run.json in primary store must propagate instead of falling through: {err}"
        );
    }
}
