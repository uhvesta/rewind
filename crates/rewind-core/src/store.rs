use crate::events::read_and_validate_events;
use crate::schema::{CanonicalEvent, RunRecord, RunStatus, RuntimeKind, StrategyKind};
use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

pub const DEFAULT_STORE_DIR: &str = ".rewind-rt/runs";

pub fn resolve_store_dir(cli_override: Option<&Path>) -> PathBuf {
    if let Some(p) = cli_override {
        return p.to_path_buf();
    }
    if let Ok(env_dir) = std::env::var("REWIND_STORE_DIR") {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    PathBuf::from(DEFAULT_STORE_DIR)
}

#[derive(Clone, Debug)]
pub struct RunStore {
    root: PathBuf,
}

impl RunStore {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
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
        hex::encode(&digest[..4])
    }

    /// Atomically allocate `<store>/<base_id>` or `<store>/<base_id>-2`, `-3`, ...
    pub fn allocate_run_dir(&self, base_id: &str) -> Result<(String, PathBuf)> {
        self.ensure_root()?;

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

        let mut suffix = 2u64;
        loop {
            let id = format!("{base_id}-{suffix}");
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

    /// Resolve exact run ID first, then unique prefix match (`>= 4` chars).
    pub fn resolve_run(&self, id_or_prefix: &str) -> Result<(String, PathBuf)> {
        if !self.root.exists() {
            bail!(
                "run '{}' not found (store directory {} does not exist)",
                id_or_prefix,
                self.root.display()
            );
        }

        let exact = self.root.join(id_or_prefix);
        if exact.is_dir() {
            return Ok((id_or_prefix.to_string(), exact));
        }

        if id_or_prefix.len() < 4 {
            bail!(
                "run '{}' not found (prefix lookup requires at least 4 characters)",
                id_or_prefix
            );
        }

        let mut matches = Vec::new();
        for entry in fs::read_dir(&self.root)
            .with_context(|| format!("failed to read store directory {}", self.root.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if let Some(name) = entry.file_name().to_str() {
                if name.starts_with(id_or_prefix) {
                    matches.push((name.to_string(), path));
                }
            }
        }
        matches.sort_by(|a, b| a.0.cmp(&b.0));

        match matches.len() {
            0 => bail!(
                "run '{}' not found in {}",
                id_or_prefix,
                self.root.display()
            ),
            1 => Ok(matches.into_iter().next().unwrap()),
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

    pub fn write_run_record(&self, run_dir: &Path, record: &RunRecord) -> Result<()> {
        let json = serde_json::to_string_pretty(record)?;
        let tmp_path = run_dir.join(".run.json.tmp");
        let final_path = run_dir.join("run.json");
        fs::write(&tmp_path, format!("{json}\n"))
            .with_context(|| format!("failed to write {}", tmp_path.display()))?;
        fs::rename(&tmp_path, &final_path)
            .with_context(|| format!("failed to rename {} -> {}", tmp_path.display(), final_path.display()))?;
        Ok(())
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
        let dir = self.root.join(run_id);
        if dir.exists() {
            fs::remove_dir_all(&dir)
                .with_context(|| format!("failed to remove run directory {}", dir.display()))?;
        }
        Ok(())
    }

    pub fn list_runs(
        &self,
        status_filter: Option<RunStatus>,
        target_substr: Option<&str>,
        limit: usize,
    ) -> Result<Vec<RunRecord>> {
        if !self.root.exists() {
            return Ok(Vec::new());
        }

        let mut records = Vec::new();
        for entry in fs::read_dir(&self.root)
            .with_context(|| format!("failed to read store directory {}", self.root.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let run_json = path.join("run.json");
            if !run_json.is_file() {
                continue;
            }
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
        }

        records.sort_by(|a, b| {
            b.started_at_utc
                .cmp(&a.started_at_utc)
                .then_with(|| a.run_id.cmp(&b.run_id))
        });

        if limit > 0 && records.len() > limit {
            records.truncate(limit);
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
    RunStatus, RuntimeKind, StrategyKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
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
        assert_eq!(base.len(), 8);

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
        let (uniq_id, _) = store.allocate_run_dir("deadbeef").unwrap();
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
}
