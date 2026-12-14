use crate::hash::feed_perturbations;
use crate::schema::{
    CanonicalEvent, EventKind, PerturbationConfig, RunRecord, RunStatus, RuntimeKind,
    StrategyKind,
};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Current on-disk JSON schema version for cached pass entries (v2: digest-addressed artifacts).
pub const CACHE_FORMAT_VERSION: u32 = 2;

/// Largest schedule/events artifact admitted into the cache object store.
pub const MAX_CACHE_OBJECT_BYTES: u64 = 64 * 1024 * 1024;

static TEMP_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Resolve the cache directory as `<store_dir>/../cache`, handling single-component paths
/// such as `"runs"` -> `"cache"` cleanly without `..` segments.
pub fn resolve_cache_dir(store_dir: &Path) -> PathBuf {
    if store_dir.file_name().is_some() {
        if let Some(parent) = store_dir.parent() {
            return if parent.as_os_str().is_empty() {
                PathBuf::from("cache")
            } else {
                parent.join("cache")
            };
        }
    }
    store_dir.join("..").join("cache")
}

fn is_truthy_env_value(val: &str) -> bool {
    let trimmed = val.trim();
    trimmed == "1"
        || trimmed.eq_ignore_ascii_case("true")
        || trimmed.eq_ignore_ascii_case("yes")
}

/// Returns `true` when `REWIND_NO_CACHE` is set to `"1"`, `"true"`, or `"yes"` (case-insensitive).
pub fn is_no_cache_env() -> bool {
    std::env::var("REWIND_NO_CACHE")
        .ok()
        .map(|v| is_truthy_env_value(&v))
        .unwrap_or(false)
}

/// Canonical inputs used to compute a deterministic pass-result cache key.
#[derive(Clone, Debug)]
pub struct CacheKeyInput<'a> {
    pub inputs_hash: &'a str,
    pub target: &'a str,
    pub strategy: StrategyKind,
    pub seed: u64,
    pub depth: u32,
    pub max_steps: u64,
    pub timeout_virtual_ns: u64,
    pub perturbations: &'a PerturbationConfig,
    pub runtime_version: &'a str,
    pub agent_version: &'a str,
    pub runtime: RuntimeKind,
    pub target_kind: &'a str,
    pub preempt_on: &'a str,
    pub granularity: &'a str,
    pub virtual_cpus: u32,
    pub timezone: &'a str,
    pub locale: &'a str,
    pub detect_external_io: bool,
    pub fail_on_external_io: bool,
    pub fault_inject: &'a [String],
    pub pct_horizon: Option<u64>,
    pub conflict_sites: &'a [String],
    pub first_concurrent_step: Option<u64>,
    pub last_concurrent_step: Option<u64>,
    /// Execution and isolation policy: a pass under one policy never satisfies another.
    pub pass_fast: bool,
    /// Warm worker pool vs cold one-shot execution mode: unsampled warm passes never satisfy cold runs.
    pub warm_pool: bool,
    pub unmanaged_block_ms: u64,
    pub wall_timeout_ms: u64,
    pub port_isolation: bool,
    pub port_range_base: Option<u16>,
    pub port_range_size: Option<u16>,
    pub port_range_start: Option<u16>,
    pub port_range_end: Option<u16>,
    pub netns: bool,
    pub snapshot: &'a crate::snapshot::SnapshotRunConfig,
    /// Adapter-supplied digest of the launch (program, args, env overrides, cwd, worker build);
    /// see `WorkerAdapter::launch_fingerprint`.
    pub launch_fingerprint: &'a str,
    /// Deterministic digest of the effective inherited parent environment seen by the worker
    /// (all non-overwritten inherited vars when `scrub_env` is off, or preserved essentials when on).
    pub inherited_env_digest: &'a str,
}

fn feed_bytes(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn feed_str(hasher: &mut Sha256, s: &str) {
    feed_bytes(hasher, s.as_bytes());
}

fn feed_opt_u64(hasher: &mut Sha256, v: Option<u64>) {
    match v {
        Some(n) => {
            hasher.update([1u8]);
            hasher.update(n.to_le_bytes());
        }
        None => hasher.update([0u8]),
    }
}

fn feed_str_slice(hasher: &mut Sha256, items: &[String]) {
    hasher.update((items.len() as u64).to_le_bytes());
    for item in items {
        feed_str(hasher, item);
    }
}

/// Compute a 64-char lowercase SHA-256 hex cache key using length-prefixed canonical encoding.
pub fn compute_cache_key(input: &CacheKeyInput<'_>) -> String {
    let mut pert_hasher = Sha256::new();
    feed_perturbations(&mut pert_hasher, input.perturbations);
    let pert_digest: [u8; 32] = pert_hasher.finalize().into();

    let mut hasher = Sha256::new();
    hasher.update(b"rewind-pass-cache-v2\0");

    feed_str(&mut hasher, input.inputs_hash);
    feed_str(&mut hasher, input.target);
    feed_str(&mut hasher, &input.strategy.to_string());
    hasher.update(input.seed.to_le_bytes());
    hasher.update(input.depth.to_le_bytes());
    hasher.update(input.max_steps.to_le_bytes());
    hasher.update(input.timeout_virtual_ns.to_le_bytes());
    hasher.update([u8::from(!input.perturbations.is_default())]);
    feed_bytes(&mut hasher, &pert_digest);
    feed_str(&mut hasher, input.runtime_version);
    feed_str(&mut hasher, input.agent_version);

    feed_str(&mut hasher, &input.runtime.to_string());
    feed_str(&mut hasher, input.target_kind);
    feed_str(&mut hasher, input.preempt_on);
    feed_str(&mut hasher, input.granularity);
    hasher.update(input.virtual_cpus.to_le_bytes());
    feed_str(&mut hasher, input.timezone);
    feed_str(&mut hasher, input.locale);
    hasher.update([u8::from(input.detect_external_io)]);
    hasher.update([u8::from(input.fail_on_external_io)]);
    feed_str_slice(&mut hasher, input.fault_inject);
    feed_opt_u64(&mut hasher, input.pct_horizon);
    feed_str_slice(&mut hasher, input.conflict_sites);
    feed_opt_u64(&mut hasher, input.first_concurrent_step);
    feed_opt_u64(&mut hasher, input.last_concurrent_step);

    hasher.update([u8::from(input.pass_fast)]);
    hasher.update([u8::from(input.warm_pool)]);
    hasher.update(input.unmanaged_block_ms.to_le_bytes());
    hasher.update(input.wall_timeout_ms.to_le_bytes());
    hasher.update([u8::from(input.port_isolation)]);
    feed_opt_u64(&mut hasher, input.port_range_base.map(u64::from));
    feed_opt_u64(&mut hasher, input.port_range_size.map(u64::from));
    feed_opt_u64(&mut hasher, input.port_range_start.map(u64::from));
    feed_opt_u64(&mut hasher, input.port_range_end.map(u64::from));
    hasher.update([u8::from(input.netns)]);
    feed_str(
        &mut hasher,
        &serde_json::to_string(input.snapshot).unwrap_or_default(),
    );
    feed_str(&mut hasher, input.launch_fingerprint);
    feed_str(&mut hasher, input.inherited_env_digest);

    hex::encode(hasher.finalize())
}

/// Serialized summary of a clean deterministic passing run stored in the result cache.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedPassResult {
    pub format_version: u32,
    pub cache_key: String,
    pub event_hash: String,
    pub event_count: u64,
    pub steps: u64,
    pub virtual_time_ns: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_concurrent_step: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_concurrent_step: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflict_sites: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_reached: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_entry: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assertion_entry: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub causal_boundary_reached: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_completion: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    pub cached_at_utc: String,
    /// SHA-256 hex of the cache-owned `schedule.bin` object (`<cache_dir>/objects/<hex>`).
    #[serde(default)]
    pub schedule_object: String,
    /// SHA-256 hex of the cache-owned `events.jsonl` object; equals `event_hash` without its
    /// `sha256:` prefix. `None` only for pass-fast passes, which never write events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub events_object: Option<String>,
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn read_bounded(path: &Path) -> Option<Vec<u8>> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_CACHE_OBJECT_BYTES {
        return None;
    }
    fs::read(path).ok()
}

/// Evidence a finished run offers for admission into the pass cache.
pub(crate) struct PassEvidence<'a> {
    pub record: &'a RunRecord,
    /// Run directory holding the run's `schedule.bin` (and `events.jsonl` when written).
    pub run_dir: &'a Path,
    /// `Some` only when this run's `events.jsonl` was read and validated.
    pub events: Option<&'a [CanonicalEvent]>,
    pub worker_had_unmanaged: bool,
    pub worker_had_external_io: bool,
    /// The worker reported no instrumentation coverage gaps.
    pub instrumentation_complete: bool,
    pub fault_specs_empty: bool,
    /// Effective pass-fast: the worker deferred events and, on a pass, wrote none by design.
    pub pass_fast: bool,
    pub first_concurrent_step: Option<u64>,
    pub last_concurrent_step: Option<u64>,
    pub conflict_sites: &'a [String],
}

/// Record-level conditions for a cacheable pass: the shared evidence rule
/// (`schema::evidence_eligibility` must say `Pass`) plus the affirmative fields a cached pass
/// must carry (replayable, target reached or entered, a non-empty event hash).
pub(crate) fn record_is_admissible_pass(record: &RunRecord) -> Result<(), &'static str> {
    match crate::schema::evidence_eligibility(record) {
        Ok(crate::schema::EvidenceKind::Pass) => {}
        Ok(crate::schema::EvidenceKind::Failure) => return Err("not_pass"),
        Err(e) => return Err(e.as_str()),
    }
    if record.status != RunStatus::Pass || record.exit_code != 0 || record.failure.is_some() {
        return Err("not_pass");
    }
    if record.replayable != Some(true) {
        return Err("replayability_not_affirmed");
    }
    if record.event_hash.trim().is_empty() || record.event_count == 0 {
        return Err("no_event_hash");
    }
    if record.target_reached != Some(true) && record.target_entry != Some(true) {
        return Err("target_not_affirmed");
    }
    Ok(())
}

/// The single admission point for the pass cache, used by the cold path
/// (`runner::finalize_worker_run`) and the warm path (`warm_worker`). Requires affirmative
/// evidence and stores the run's `schedule.bin` (and `events.jsonl`, when written) as immutable
/// digest-addressed objects copied into the cache, so a later hit never depends on the source run
/// directory (which retention deletes). Returns the rejection reason when not admitted.
pub(crate) fn admit_pass(
    cache: &ResultCache,
    cache_key: String,
    ev: &PassEvidence<'_>,
) -> Result<(), &'static str> {
    let record = ev.record;
    record_is_admissible_pass(record)?;
    if !ev.fault_specs_empty {
        return Err("fault_specs");
    }
    if ev.worker_had_unmanaged {
        return Err("unmanaged_flag");
    }
    if ev.worker_had_external_io {
        return Err("external_io_flag");
    }
    if !ev.instrumentation_complete {
        return Err("instrumentation_gaps");
    }
    let events_object = match ev.events {
        Some(evs) => {
            if evs
                .iter()
                .any(|e| matches!(e.kind, EventKind::Unmanaged | EventKind::ExternalIo))
            {
                return Err("unmanaged_or_external_io_event");
            }
            let bytes =
                read_bounded(&ev.run_dir.join("events.jsonl")).ok_or("events_unreadable")?;
            if crate::events::compute_event_hash(&bytes) != record.event_hash {
                return Err("event_hash_mismatch");
            }
            Some(cache.put_object(&bytes).map_err(|_| "object_write_failed")?)
        }
        None => {
            // Only a pass-fast pass legitimately has no events; it must carry the worker's
            // affirmative completion receipt instead.
            if !ev.pass_fast {
                return Err("events_not_parsed");
            }
            if record.valid_completion != Some(true) {
                return Err("fast_pass_without_completion_receipt");
            }
            None
        }
    };
    let schedule = read_bounded(&ev.run_dir.join("schedule.bin"))
        .filter(|b| !b.is_empty())
        .ok_or("schedule_missing")?;
    let schedule_object = cache
        .put_object(&schedule)
        .map_err(|_| "object_write_failed")?;
    let scrubber = crate::bazel_wrap::SecretScrubber::from_ambient_env();
    let expanded_command = crate::runner::expand_rewind_argfiles_in_command(&record.command);
    let entry = CachedPassResult {
        format_version: CACHE_FORMAT_VERSION,
        cache_key,
        event_hash: record.event_hash.clone(),
        event_count: record.event_count,
        steps: record.steps,
        virtual_time_ns: record.virtual_time_ns,
        first_concurrent_step: ev.first_concurrent_step,
        last_concurrent_step: ev.last_concurrent_step,
        conflict_sites: ev.conflict_sites.to_vec(),
        target_reached: record.target_reached,
        target_name: record.target_name.clone(),
        target_entry: record.target_entry,
        assertion_entry: record.assertion_entry,
        causal_boundary_reached: record.causal_boundary_reached,
        valid_completion: record.valid_completion,
        source_run_id: Some(record.run_id.clone()),
        command: scrubber.scrub_argv(&expanded_command),
        cached_at_utc: chrono::Utc::now().to_rfc3339(),
        schedule_object,
        events_object,
    };
    cache.put(&entry).map_err(|_| "entry_write_failed")
}

/// Returns `true` ONLY when the run is a clean deterministic pass free of failures,
/// unmanaged execution, and external I/O.
pub fn is_clean_deterministic_pass(
    status: RunStatus,
    has_failure: bool,
    event_hash: &str,
    events: Option<&[CanonicalEvent]>,
    had_unmanaged_flag: bool,
    had_external_io_flag: bool,
) -> bool {
    if status != RunStatus::Pass
        || has_failure
        || event_hash.trim().is_empty()
        || had_unmanaged_flag
        || had_external_io_flag
    {
        return false;
    }

    if let Some(evs) = events {
        if evs.iter().any(|ev| {
            matches!(ev.kind, EventKind::Unmanaged | EventKind::ExternalIo)
        }) {
            return false;
        }
    }

    true
}

/// Returns `true` ONLY when the run is a clean deterministic pass AND `replayable != Some(false)`.
pub fn is_replayable_deterministic_pass(
    status: RunStatus,
    has_failure: bool,
    event_hash: &str,
    events: Option<&[CanonicalEvent]>,
    had_unmanaged_flag: bool,
    had_external_io_flag: bool,
    replayable: Option<bool>,
) -> bool {
    if replayable == Some(false) {
        return false;
    }
    is_clean_deterministic_pass(
        status,
        has_failure,
        event_hash,
        events,
        had_unmanaged_flag,
        had_external_io_flag,
    )
}

/// Content-addressed on-disk cache of clean deterministic pass results.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResultCache {
    cache_dir: PathBuf,
}

impl ResultCache {
    /// Create a `ResultCache` rooted at an explicit `cache_dir`.
    pub fn new(cache_dir: PathBuf) -> Self {
        Self { cache_dir }
    }

    /// Create a `ResultCache` using `resolve_cache_dir(store_dir)`.
    pub fn for_store_dir(store_dir: &Path) -> Self {
        Self {
            cache_dir: resolve_cache_dir(store_dir),
        }
    }

    /// Return the root directory for this cache.
    pub fn cache_dir(&self) -> &Path {
        &self.cache_dir
    }

    /// Return `<cache_dir>/<key>.json` for a cache key.
    pub fn entry_path(&self, key: &str) -> PathBuf {
        self.cache_dir.join(format!("{key}.json"))
    }

    /// Look up a cached pass result by key, returning `None` on miss or corrupt/incompatible entry.
    pub fn get(&self, key: &str) -> Option<CachedPassResult> {
        let path = self.entry_path(key);
        let raw = fs::read_to_string(path).ok()?;
        let mut parsed: CachedPassResult = serde_json::from_str(&raw).ok()?;
        if parsed.format_version != CACHE_FORMAT_VERSION
            || parsed.cache_key != key
            || parsed.event_hash.trim().is_empty()
            || !is_sha256_hex(&parsed.schedule_object)
            || parsed.events_object.as_deref().is_some_and(|d| {
                !is_sha256_hex(d) || parsed.event_hash.strip_prefix("sha256:") != Some(d)
            })
        {
            return None;
        }
        if parsed
            .command
            .iter()
            .any(|arg| crate::runner::is_rewind_argfile_token(arg))
        {
            let expanded = crate::runner::expand_rewind_argfiles_in_command(&parsed.command);
            if expanded
                .iter()
                .any(|arg| crate::runner::is_rewind_argfile_token(arg))
            {
                return None;
            }
            parsed.command = expanded;
        }
        Some(parsed)
    }

    /// Return `<cache_dir>/objects/<sha256-hex>`.
    pub fn object_path(&self, digest: &str) -> PathBuf {
        self.cache_dir.join("objects").join(digest)
    }

    /// Store `bytes` as an immutable object named by its SHA-256 hex (a copy, never a link to a
    /// run directory). Identical content is stored once. Returns the digest.
    pub fn put_object(&self, bytes: &[u8]) -> Result<String> {
        if bytes.len() as u64 > MAX_CACHE_OBJECT_BYTES {
            bail!("cache object too large ({} bytes)", bytes.len());
        }
        let digest = hex::encode(Sha256::digest(bytes));
        let path = self.object_path(&digest);
        if fs::metadata(&path).is_ok_and(|m| m.len() == bytes.len() as u64) {
            return Ok(digest);
        }
        let dir = self.cache_dir.join("objects");
        fs::create_dir_all(&dir)
            .with_context(|| format!("failed to create {}", dir.display()))?;
        let seq = TEMP_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!(".tmp-{digest}-{}-{seq}", std::process::id()));
        // No fsync (see `put`): a torn object fails digest verification and is a miss.
        let res = fs::write(&tmp, bytes).and_then(|()| fs::rename(&tmp, &path));
        if let Err(err) = res {
            let _ = fs::remove_file(&tmp);
            return Err(err).with_context(|| format!("failed to store {}", path.display()));
        }
        Ok(digest)
    }

    /// Load an object and verify its content against its digest name. Missing, oversized or
    /// corrupt objects return `None` (corrupt ones are removed).
    pub fn load_object(&self, digest: &str) -> Option<Vec<u8>> {
        if !is_sha256_hex(digest) {
            return None;
        }
        let path = self.object_path(digest);
        let bytes = read_bounded(&path)?;
        if hex::encode(Sha256::digest(&bytes)) != digest {
            let _ = fs::remove_file(&path);
            return None;
        }
        Some(bytes)
    }

    /// Atomically write a `CachedPassResult` into `<cache_dir>/<key>.json` via temp file + rename.
    pub fn put(&self, entry: &CachedPassResult) -> Result<()> {
        if entry.cache_key.trim().is_empty()
            || entry.cache_key.contains('/')
            || entry.cache_key.contains('\\')
            || entry.cache_key.contains("..")
        {
            bail!("invalid cache key '{}'", entry.cache_key);
        }

        fs::create_dir_all(&self.cache_dir).with_context(|| {
            format!(
                "failed to create cache directory {}",
                self.cache_dir.display()
            )
        })?;

        let scrubber = crate::bazel_wrap::SecretScrubber::from_ambient_env();
        let mut sanitized = entry.clone();
        let expanded_command = crate::runner::expand_rewind_argfiles_in_command(&entry.command);
        sanitized.command = scrubber.scrub_argv(&expanded_command);
        let json = serde_json::to_vec_pretty(&sanitized)
            .context("failed to serialize cached pass result")?;

        let seq = TEMP_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(
            ".tmp-{}-{}-{}.json",
            entry.cache_key,
            std::process::id(),
            seq
        );
        let tmp_path = self.cache_dir.join(tmp_name);
        let final_path = self.entry_path(&entry.cache_key);

        let write_result = (|| -> Result<()> {
            let mut f = File::create(&tmp_path).with_context(|| {
                format!("failed to create temp cache file {}", tmp_path.display())
            })?;
            f.write_all(&json)?;
            // No sync_all(): entries are disposable and a torn or missing entry is
            // already a miss in `get`, while macOS F_FULLFSYNC costs ~7 ms per seed.
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        if let Err(err) = fs::rename(&tmp_path, &final_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err).with_context(|| {
                format!(
                    "failed to atomically rename {} -> {}",
                    tmp_path.display(),
                    final_path.display()
                )
            });
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use tempfile::tempdir;

    fn sample_key_input<'a>(
        perturbations: &'a PerturbationConfig,
        fault_inject: &'a [String],
        conflict_sites: &'a [String],
    ) -> CacheKeyInput<'a> {
        CacheKeyInput {
            inputs_hash: "sha256:inputs01",
            target: "tests/test_app.py::test_concurrent",
            strategy: StrategyKind::Pct,
            seed: 42,
            depth: 3,
            max_steps: 10_000,
            timeout_virtual_ns: 30_000_000_000,
            perturbations,
            runtime_version: "3.12.0",
            agent_version: "0.1.0",
            runtime: RuntimeKind::Python,
            target_kind: "pytest",
            preempt_on: "line",
            granularity: "full",
            virtual_cpus: 4,
            timezone: "UTC",
            locale: "ROOT",
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject,
            pct_horizon: None,
            conflict_sites,
            first_concurrent_step: None,
            last_concurrent_step: None,
            pass_fast: false,
            warm_pool: false,
            unmanaged_block_ms: 2000,
            wall_timeout_ms: 300_000,
            port_isolation: false,
            port_range_base: None,
            port_range_size: None,
            port_range_start: None,
            port_range_end: None,
            netns: false,
            snapshot: &DEFAULT_SNAPSHOT,
            launch_fingerprint: "",
            inherited_env_digest: "",
        }
    }

    static DEFAULT_SNAPSHOT: crate::snapshot::SnapshotRunConfig =
        crate::snapshot::SnapshotRunConfig {
            mode: crate::snapshot::SnapshotMode::None,
            criu_vm: None,
            threshold_steps: None,
            turbo_prefix_until_step: None,
            jdk_vendor: None,
            jdk_version: None,
        };

    fn make_event(kind: EventKind) -> CanonicalEvent {
        CanonicalEvent {
            step: 1,
            t: 100,
            tid: "T0".to_string(),
            kind,
            op: "op".to_string(),
            loc: "app.py:1".to_string(),
            res: "r".to_string(),
            detail: String::new(),
        }
    }

    #[test]
    fn resolve_cache_dir_handles_nested_and_single_component_paths() {
        assert_eq!(
            resolve_cache_dir(Path::new(".rewind-rt/runs")),
            PathBuf::from(".rewind-rt/cache")
        );
        assert_eq!(
            resolve_cache_dir(Path::new("/tmp/proj/.rewind/runs")),
            PathBuf::from("/tmp/proj/.rewind/cache")
        );
        assert_eq!(
            resolve_cache_dir(Path::new("runs")),
            PathBuf::from("cache")
        );
        assert_eq!(
            resolve_cache_dir(Path::new("runs/")),
            PathBuf::from("cache")
        );
    }

    #[test]
    fn is_no_cache_env_parses_truthy_values_case_insensitively() {
        let prev = std::env::var_os("REWIND_NO_CACHE");

        for truthy in ["1", "true", "TRUE", "True", "yes", "YES", "  YeS  "] {
            std::env::set_var("REWIND_NO_CACHE", truthy);
            assert!(is_no_cache_env(), "expected {truthy:?} to be truthy");
        }

        for falsy in ["0", "false", "no", "", "maybe"] {
            std::env::set_var("REWIND_NO_CACHE", falsy);
            assert!(!is_no_cache_env(), "expected {falsy:?} to be falsy");
        }

        std::env::remove_var("REWIND_NO_CACHE");
        assert!(!is_no_cache_env());

        if let Some(val) = prev {
            std::env::set_var("REWIND_NO_CACHE", val);
        }
    }

    #[test]
    fn compute_cache_key_is_deterministic_and_sensitive_to_every_input() {
        let default_pert = PerturbationConfig::default();
        let empty_vec: Vec<String> = Vec::new();
        let base_in = sample_key_input(&default_pert, &empty_vec, &empty_vec);
        let base_key = compute_cache_key(&base_in);
        assert_eq!(base_key.len(), 64);
        assert_eq!(base_key, compute_cache_key(&base_in));

        let mut seen = HashSet::from([base_key.clone()]);
        let mut record_variant = |label: &str, key: String| {
            assert!(seen.insert(key), "cache key collision for {label}");
        };

        {
            let mut k = base_in.clone();
            k.inputs_hash = "sha256:inputs02";
            record_variant("inputs_hash", compute_cache_key(&k));
        }
        {
            let mut k = base_in.clone();
            k.target = "tests/test_app.py::test_other";
            record_variant("target", compute_cache_key(&k));
        }
        {
            let mut k = base_in.clone();
            k.strategy = StrategyKind::Guided;
            record_variant("strategy", compute_cache_key(&k));
        }
        {
            let mut k = base_in.clone();
            k.seed = 43;
            record_variant("seed", compute_cache_key(&k));
        }
        {
            let mut k = base_in.clone();
            k.depth = 4;
            record_variant("depth", compute_cache_key(&k));
        }
        {
            let mut k = base_in.clone();
            k.max_steps = 10_001;
            record_variant("max_steps", compute_cache_key(&k));
        }
        {
            let mut k = base_in.clone();
            k.timeout_virtual_ns = 30_000_000_001;
            record_variant("timeout_virtual_ns", compute_cache_key(&k));
        }
        {
            let pert = PerturbationConfig {
                collection_shuffle: true,
                ..Default::default()
            };
            let mut k = base_in.clone();
            k.perturbations = &pert;
            record_variant("perturbations", compute_cache_key(&k));
        }
        {
            let mut k = base_in.clone();
            k.runtime_version = "3.12.1";
            record_variant("runtime_version", compute_cache_key(&k));
        }
        {
            let mut k = base_in.clone();
            k.agent_version = "0.2.0";
            record_variant("agent_version", compute_cache_key(&k));
        }
        {
            let mut k = base_in.clone();
            k.runtime = RuntimeKind::Jvm;
            record_variant("runtime", compute_cache_key(&k));
        }
        {
            let mut k = base_in.clone();
            k.target_kind = "junit5";
            record_variant("target_kind", compute_cache_key(&k));
        }
        {
            let mut k = base_in.clone();
            k.preempt_on = "sync";
            record_variant("preempt_on", compute_cache_key(&k));
        }
        {
            let mut k = base_in.clone();
            k.granularity = "coarse";
            record_variant("granularity", compute_cache_key(&k));
        }
        {
            let mut k = base_in.clone();
            k.virtual_cpus = 8;
            record_variant("virtual_cpus", compute_cache_key(&k));
        }
        {
            let mut k = base_in.clone();
            k.timezone = "Asia/Tokyo";
            record_variant("timezone", compute_cache_key(&k));
        }
        {
            let mut k = base_in.clone();
            k.locale = "en_US";
            record_variant("locale", compute_cache_key(&k));
        }
        {
            let mut k = base_in.clone();
            k.detect_external_io = true;
            record_variant("detect_external_io", compute_cache_key(&k));
        }
        {
            let mut k = base_in.clone();
            k.fail_on_external_io = true;
            record_variant("fail_on_external_io", compute_cache_key(&k));
        }
        {
            let faults = vec!["net-error".to_string()];
            let mut k = base_in.clone();
            k.fault_inject = &faults;
            record_variant("fault_inject", compute_cache_key(&k));
        }
        {
            let mut k = base_in.clone();
            k.pct_horizon = Some(64);
            record_variant("pct_horizon", compute_cache_key(&k));
        }
        {
            let sites = vec!["app.py:12".to_string()];
            let mut k = base_in.clone();
            k.conflict_sites = &sites;
            record_variant("conflict_sites", compute_cache_key(&k));
        }
        {
            let mut k = base_in.clone();
            k.first_concurrent_step = Some(2);
            record_variant("first_concurrent_step", compute_cache_key(&k));
        }
        {
            let mut k = base_in.clone();
            k.last_concurrent_step = Some(15);
            record_variant("last_concurrent_step", compute_cache_key(&k));
        }
        // Execution / isolation policy (A4:C01): one field at a time.
        let turbo = crate::snapshot::SnapshotRunConfig {
            mode: crate::snapshot::SnapshotMode::Turbo,
            ..Default::default()
        };
        let snapshot_threshold = crate::snapshot::SnapshotRunConfig {
            threshold_steps: Some(10),
            ..Default::default()
        };
        let policy_variants: Vec<(&str, Box<dyn Fn(&mut CacheKeyInput<'_>)>)> = vec![
            ("pass_fast", Box::new(|k: &mut CacheKeyInput<'_>| k.pass_fast = true)),
            ("warm_pool", Box::new(|k: &mut CacheKeyInput<'_>| k.warm_pool = true)),
            ("unmanaged_block_ms", Box::new(|k: &mut CacheKeyInput<'_>| k.unmanaged_block_ms = 2001)),
            ("wall_timeout_ms", Box::new(|k: &mut CacheKeyInput<'_>| k.wall_timeout_ms = 300_001)),
            ("port_isolation", Box::new(|k: &mut CacheKeyInput<'_>| k.port_isolation = true)),
            ("port_range_base", Box::new(|k: &mut CacheKeyInput<'_>| k.port_range_base = Some(20_000))),
            ("port_range_size", Box::new(|k: &mut CacheKeyInput<'_>| k.port_range_size = Some(64))),
            ("port_range_start", Box::new(|k: &mut CacheKeyInput<'_>| k.port_range_start = Some(20_064))),
            ("port_range_end", Box::new(|k: &mut CacheKeyInput<'_>| k.port_range_end = Some(20_127))),
            ("netns", Box::new(|k: &mut CacheKeyInput<'_>| k.netns = true)),
            ("launch_fingerprint", Box::new(|k: &mut CacheKeyInput<'_>| k.launch_fingerprint = "env:FOO=1")),
            ("inherited_env_digest", Box::new(|k: &mut CacheKeyInput<'_>| k.inherited_env_digest = "sha256:abcd")),
        ];
        for (label, mutate) in policy_variants {
            let mut k = base_in.clone();
            mutate(&mut k);
            record_variant(label, compute_cache_key(&k));
        }
        {
            let mut k = base_in.clone();
            k.snapshot = &turbo;
            record_variant("snapshot.mode", compute_cache_key(&k));
            k.snapshot = &snapshot_threshold;
            record_variant("snapshot.threshold_steps", compute_cache_key(&k));
        }

        // Verify length-prefixing prevents boundary ambiguity between adjacent string fields.
        let mut a = base_in.clone();
        a.target = "ab";
        a.target_kind = "c";
        let mut b = base_in.clone();
        b.target = "a";
        b.target_kind = "bc";
        assert_ne!(compute_cache_key(&a), compute_cache_key(&b));
    }

    #[test]
    fn result_cache_layout_and_put_get_roundtrip() {
        let dir = tempdir().unwrap();
        let store_dir = dir.path().join(".rewind/runs");
        let cache = ResultCache::for_store_dir(&store_dir);

        assert_eq!(cache.cache_dir(), dir.path().join(".rewind/cache"));
        assert_eq!(
            cache.entry_path("abc123"),
            dir.path().join(".rewind/cache/abc123.json")
        );

        assert!(cache.get("abc123").is_none());

        let entry = CachedPassResult {
            format_version: CACHE_FORMAT_VERSION,
            cache_key: "abc123".to_string(),
            event_hash: "sha256:deadbeef".to_string(),
            event_count: 25,
            steps: 18,
            virtual_time_ns: 42_000,
            first_concurrent_step: Some(3),
            last_concurrent_step: Some(16),
            conflict_sites: vec!["Counter.java:42".to_string()],
            target_reached: Some(true),
            target_name: Some("CounterTest#inc".to_string()),
            target_entry: Some(true),
            assertion_entry: Some(true),
            causal_boundary_reached: Some(true),
            valid_completion: Some(true),
            source_run_id: None,
            command: Vec::new(),
            cached_at_utc: "2026-12-10T00:00:00Z".to_string(),
            schedule_object: "a".repeat(64),
            events_object: None,
        };

        cache.put(&entry).unwrap();
        assert!(cache.entry_path("abc123").is_file());
        assert_eq!(cache.get("abc123"), Some(entry.clone()));

        // Entries missing the 4 optional telemetry booleans deserialize with None.
        let mut sparse_json = serde_json::json!({
            "formatVersion": CACHE_FORMAT_VERSION,
            "cacheKey": "sparse123",
            "eventHash": "sha256:deadbeef",
            "eventCount": 1,
            "steps": 1,
            "virtualTimeNs": 0,
            "cachedAtUtc": "2026-12-10T00:00:00Z",
            "scheduleObject": "b".repeat(64)
        });
        fs::write(
            cache.entry_path("sparse123"),
            serde_json::to_vec(&sparse_json).unwrap(),
        )
        .unwrap();
        let sparse_loaded = cache.get("sparse123").unwrap();
        assert_eq!(sparse_loaded.target_entry, None);
        assert_eq!(sparse_loaded.assertion_entry, None);
        assert_eq!(sparse_loaded.causal_boundary_reached, None);
        assert_eq!(sparse_loaded.valid_completion, None);

        // Inconsistent artifact fields are rejected on read: no schedule object (v1-shaped
        // entry), a malformed digest, or an events object that is not the event hash.
        for (field, value) in [
            ("scheduleObject", serde_json::json!(null)),
            ("scheduleObject", serde_json::json!("not-a-digest")),
            ("eventsObject", serde_json::json!("c".repeat(64))),
        ] {
            let mut bad = sparse_json.clone();
            if value.is_null() {
                bad.as_object_mut().unwrap().remove(field);
            } else {
                bad[field] = value;
            }
            fs::write(cache.entry_path("sparse123"), serde_json::to_vec(&bad).unwrap()).unwrap();
            assert!(cache.get("sparse123").is_none(), "{field}");
        }
        sparse_json["formatVersion"] = serde_json::json!(1);
        fs::write(cache.entry_path("sparse123"), serde_json::to_vec(&sparse_json).unwrap()).unwrap();
        assert!(cache.get("sparse123").is_none(), "v1 entries are misses");

        // Mismatched cache_key or format_version or corrupt JSON must return None.
        let mut wrong_version = entry.clone();
        wrong_version.format_version = 99;
        fs::write(
            cache.entry_path("abc123"),
            serde_json::to_vec(&wrong_version).unwrap(),
        )
        .unwrap();
        assert!(cache.get("abc123").is_none());

        fs::write(cache.entry_path("abc123"), b"{not valid json").unwrap();
        assert!(cache.get("abc123").is_none());

        // A torn (truncated) entry, as an unsynced put may leave after a crash, is a miss
        // and is simply overwritten by the next put.
        let full = serde_json::to_vec_pretty(&entry).unwrap();
        fs::write(cache.entry_path("abc123"), &full[..full.len() / 2]).unwrap();
        assert!(cache.get("abc123").is_none());
        fs::write(cache.entry_path("abc123"), b"").unwrap();
        assert!(cache.get("abc123").is_none());
        cache.put(&entry).unwrap();
        assert_eq!(cache.get("abc123"), Some(entry.clone()));
        assert!(fs::read_dir(cache.cache_dir())
            .unwrap()
            .all(|e| !e.unwrap().file_name().to_string_lossy().starts_with(".tmp-")));
    }

    #[test]
    fn is_clean_deterministic_pass_strictly_excludes_unsafe_and_non_pass_runs() {
        let clean_events = vec![make_event(EventKind::RunStart), make_event(EventKind::Step)];
        assert!(is_clean_deterministic_pass(
            RunStatus::Pass,
            false,
            "sha256:1234",
            Some(&clean_events),
            false,
            false,
        ));
        assert!(is_clean_deterministic_pass(
            RunStatus::Pass,
            false,
            "sha256:1234",
            None,
            false,
            false,
        ));

        // Non-pass statuses including Divergence must be excluded.
        for bad_status in [
            RunStatus::Fail,
            RunStatus::Deadlock,
            RunStatus::Timeout,
            RunStatus::Divergence,
            RunStatus::UnmanagedError,
            RunStatus::Error,
        ] {
            assert!(
                !is_clean_deterministic_pass(
                    bad_status,
                    false,
                    "sha256:1234",
                    Some(&clean_events),
                    false,
                    false,
                ),
                "status {bad_status:?} must not be cached"
            );
        }

        // Failure present, empty event hash, or flags must be excluded.
        assert!(!is_clean_deterministic_pass(
            RunStatus::Pass,
            true,
            "sha256:1234",
            Some(&clean_events),
            false,
            false,
        ));
        assert!(!is_clean_deterministic_pass(
            RunStatus::Pass,
            false,
            "   ",
            Some(&clean_events),
            false,
            false,
        ));
        assert!(!is_clean_deterministic_pass(
            RunStatus::Pass,
            false,
            "sha256:1234",
            Some(&clean_events),
            true,
            false,
        ));
        assert!(!is_clean_deterministic_pass(
            RunStatus::Pass,
            false,
            "sha256:1234",
            Some(&clean_events),
            false,
            true,
        ));

        // UNMANAGED and EXTERNAL_IO events must be excluded even if status == Pass and flags == false.
        let with_unmanaged = vec![
            make_event(EventKind::RunStart),
            make_event(EventKind::Unmanaged),
        ];
        assert!(!is_clean_deterministic_pass(
            RunStatus::Pass,
            false,
            "sha256:1234",
            Some(&with_unmanaged),
            false,
            false,
        ));

        let with_external_io = vec![
            make_event(EventKind::RunStart),
            make_event(EventKind::ExternalIo),
        ];
        assert!(!is_clean_deterministic_pass(
            RunStatus::Pass,
            false,
            "sha256:1234",
            Some(&with_external_io),
            false,
            false,
        ));
    }

    #[test]
    fn is_replayable_deterministic_pass_respects_replayable_flag() {
        let clean_events = vec![make_event(EventKind::RunStart), make_event(EventKind::Step)];
        assert!(is_replayable_deterministic_pass(
            RunStatus::Pass,
            false,
            "sha256:1234",
            Some(&clean_events),
            false,
            false,
            None,
        ));
        assert!(is_replayable_deterministic_pass(
            RunStatus::Pass,
            false,
            "sha256:1234",
            Some(&clean_events),
            false,
            false,
            Some(true),
        ));
        assert!(!is_replayable_deterministic_pass(
            RunStatus::Pass,
            false,
            "sha256:1234",
            Some(&clean_events),
            false,
            false,
            Some(false),
        ));
    }

    #[test]
    fn put_and_admit_pass_scrub_secrets_from_command() {
        struct EnvGuard(&'static str);
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                std::env::remove_var(self.0);
            }
        }
        const ENV_KEY: &str = "REWIND_CACHE_TEST_API_SECRET";
        const AMBIENT_SECRET: &str = "ambient_super_secret_value_98765";
        std::env::set_var(ENV_KEY, AMBIENT_SECRET);
        let _guard = EnvGuard(ENV_KEY);

        let dir = tempdir().unwrap();
        let cache = ResultCache::new(dir.path().join("cache"));
        let raw_command = vec![
            "java".to_string(),
            "--password".to_string(),
            "supersecret".to_string(),
            "-Dapi.token=ghp_1234567890abcdef1234567890abcdef1234".to_string(),
            format!("-Dcustom.flag={AMBIENT_SECRET}"),
            "-Duser.timezone=UTC".to_string(),
        ];

        // 1. Direct `ResultCache::put` sanitizes `command` before serializing JSON to disk.
        let entry = CachedPassResult {
            format_version: CACHE_FORMAT_VERSION,
            cache_key: "scrub_put_key".to_string(),
            event_hash: "sha256:deadbeef".to_string(),
            event_count: 2,
            steps: 1,
            virtual_time_ns: 100,
            first_concurrent_step: None,
            last_concurrent_step: None,
            conflict_sites: Vec::new(),
            target_reached: Some(true),
            target_name: Some("FooTest#bar".to_string()),
            target_entry: Some(true),
            assertion_entry: Some(true),
            causal_boundary_reached: Some(true),
            valid_completion: Some(true),
            source_run_id: Some("run-1".to_string()),
            command: raw_command.clone(),
            cached_at_utc: "2026-12-13T00:00:00Z".to_string(),
            schedule_object: "a".repeat(64),
            events_object: None,
        };
        cache.put(&entry).unwrap();

        let disk_json = fs::read_to_string(cache.entry_path("scrub_put_key")).unwrap();
        assert!(!disk_json.contains("supersecret"), "{disk_json}");
        assert!(
            !disk_json.contains("ghp_1234567890abcdef1234567890abcdef1234"),
            "{disk_json}"
        );
        assert!(!disk_json.contains(AMBIENT_SECRET), "{disk_json}");
        assert!(disk_json.contains("-Duser.timezone=UTC"), "{disk_json}");

        let loaded = cache.get("scrub_put_key").unwrap();
        assert_eq!(
            loaded.command,
            vec![
                "java".to_string(),
                "--password".to_string(),
                "[REDACTED]".to_string(),
                "-Dapi.token=[REDACTED]".to_string(),
                format!("-Dcustom.flag=[REDACTED:{ENV_KEY}]"),
                "-Duser.timezone=UTC".to_string(),
            ]
        );

        // 2. `admit_pass` also scrubs `record.command`.
        let run_dir = dir.path().join("run");
        fs::create_dir_all(&run_dir).unwrap();
        let events = vec![make_event(EventKind::RunStart), make_event(EventKind::Step)];
        let events_bytes = b"{\"step\":1}\n";
        fs::write(run_dir.join("events.jsonl"), events_bytes).unwrap();
        fs::write(run_dir.join("schedule.bin"), b"sched-bytes").unwrap();
        let event_hash = crate::events::compute_event_hash(events_bytes);

        let record = RunRecord {
            format_version: 1,
            run_id: "run-admit-1".to_string(),
            runtime: RuntimeKind::Jvm,
            runtime_version: "21".to_string(),
            target: "FooTest#bar".to_string(),
            command: raw_command,
            inputs_hash: "sha256:in".to_string(),
            strategy: StrategyKind::Pct,
            seed: 7,
            depth: 2,
            max_steps: 1000,
            timeout_virtual_ns: 1_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status: RunStatus::Pass,
            exit_code: 0,
            steps: 10,
            virtual_time_ns: 500,
            event_count: 2,
            event_hash,
            failure: None,
            started_at_utc: "2026-12-13T00:00:00Z".to_string(),
            duration_ms: 12,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "sync".to_string(),
            virtual_cpus: 2,
            timezone: "UTC".to_string(),
            locale: "ROOT".to_string(),
            replayable: Some(true),
            unmanaged_threads_observed: None,
            unmanaged_thread_names: None,
            target_reached: Some(true),
            target_name: Some("FooTest#bar".to_string()),
            target_entry: Some(true),
            assertion_entry: Some(true),
            causal_boundary_reached: Some(true),
            valid_completion: Some(true),
            first_blocker: None,
            fault_telemetry: None,
            perturbation_induced: None,
            perturbation_kind: None,
            signature_matched: None,
            matched_signature: None,
            perturbations: PerturbationConfig::default(),
        };
        let ev = PassEvidence {
            record: &record,
            run_dir: &run_dir,
            events: Some(&events),
            worker_had_unmanaged: false,
            worker_had_external_io: false,
            instrumentation_complete: true,
            fault_specs_empty: true,
            pass_fast: false,
            first_concurrent_step: None,
            last_concurrent_step: None,
            conflict_sites: &[],
        };
        admit_pass(&cache, "scrub_admit_key".to_string(), &ev).unwrap();
        let admitted = cache.get("scrub_admit_key").unwrap();
        assert_eq!(admitted.command, loaded.command);
    }

    #[test]
    fn put_and_admit_pass_expand_argfiles_and_get_rejects_missing_argfile() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ResultCache::new(dir.path().join("cache"));
        let argfile = dir.path().join("rewind-77-1-cafe1234.args");
        let cp = "/opt/a.jar:/opt/dir with spaces/b.jar";
        fs::write(&argfile, format!("-cp \"{cp}\"\n")).unwrap();

        let raw_command = vec![
            "/jdk/bin/java".to_string(),
            format!("@{}", argfile.display()),
            "dev.rewind.agent.RewindRunner".to_string(),
        ];

        // 1. `ResultCache::put` persists `-cp <cp>` rather than `@rewind-*.args`.
        let entry = CachedPassResult {
            format_version: CACHE_FORMAT_VERSION,
            cache_key: "expand_put_key".to_string(),
            event_hash: "sha256:deadbeef".to_string(),
            event_count: 1,
            steps: 1,
            virtual_time_ns: 10,
            first_concurrent_step: None,
            last_concurrent_step: None,
            conflict_sites: Vec::new(),
            target_reached: Some(true),
            target_name: Some("FooTest#bar".to_string()),
            target_entry: Some(true),
            assertion_entry: Some(true),
            causal_boundary_reached: Some(true),
            valid_completion: Some(true),
            source_run_id: Some("run-1".to_string()),
            command: raw_command.clone(),
            cached_at_utc: "2026-12-13T00:00:00Z".to_string(),
            schedule_object: "b".repeat(64),
            events_object: None,
        };
        cache.put(&entry).unwrap();
        let disk_json = fs::read_to_string(cache.entry_path("expand_put_key")).unwrap();
        assert!(disk_json.contains(cp), "{disk_json}");
        assert!(!disk_json.contains("rewind-77-1-cafe1234.args"), "{disk_json}");
        let loaded = cache.get("expand_put_key").unwrap();
        assert_eq!(
            loaded.command,
            vec![
                "/jdk/bin/java".to_string(),
                "-cp".to_string(),
                cp.to_string(),
                "dev.rewind.agent.RewindRunner".to_string(),
            ]
        );

        // 2. `admit_pass` also expands argfiles even before deleting the source run dir.
        let run_dir = dir.path().join("run");
        fs::create_dir_all(&run_dir).unwrap();
        let events = vec![make_event(EventKind::RunStart)];
        let events_bytes = b"{\"step\":0}\n";
        fs::write(run_dir.join("events.jsonl"), events_bytes).unwrap();
        fs::write(run_dir.join("schedule.bin"), b"sched").unwrap();
        let record = RunRecord {
            format_version: 1,
            run_id: "run-argfile".to_string(),
            runtime: RuntimeKind::Jvm,
            runtime_version: "21".to_string(),
            target: "FooTest#bar".to_string(),
            command: raw_command,
            inputs_hash: "sha256:in".to_string(),
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 2,
            max_steps: 100,
            timeout_virtual_ns: 1_000,
            parent_run_id: None,
            fork_from_step: None,
            status: RunStatus::Pass,
            exit_code: 0,
            steps: 1,
            virtual_time_ns: 10,
            event_count: 1,
            event_hash: crate::events::compute_event_hash(events_bytes),
            failure: None,
            started_at_utc: "2026-12-13T00:00:00Z".to_string(),
            duration_ms: 1,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "sync".to_string(),
            virtual_cpus: 2,
            timezone: "UTC".to_string(),
            locale: "ROOT".to_string(),
            replayable: Some(true),
            unmanaged_threads_observed: None,
            unmanaged_thread_names: None,
            target_reached: Some(true),
            target_name: Some("FooTest#bar".to_string()),
            target_entry: Some(true),
            assertion_entry: Some(true),
            causal_boundary_reached: Some(true),
            valid_completion: Some(true),
            first_blocker: None,
            fault_telemetry: None,
            perturbation_induced: None,
            perturbation_kind: None,
            signature_matched: None,
            matched_signature: None,
            perturbations: PerturbationConfig::default(),
        };
        admit_pass(
            &cache,
            "expand_admit_key".to_string(),
            &PassEvidence {
                record: &record,
                run_dir: &run_dir,
                events: Some(&events),
                worker_had_unmanaged: false,
                worker_had_external_io: false,
                instrumentation_complete: true,
                fault_specs_empty: true,
                pass_fast: false,
                first_concurrent_step: None,
                last_concurrent_step: None,
                conflict_sites: &[],
            },
        )
        .unwrap();
        let _ = fs::remove_file(&argfile);
        let admitted = cache.get("expand_admit_key").unwrap();
        assert_eq!(admitted.command, loaded.command);

        // 3. A legacy cache entry on disk referencing a deleted `@rewind-*.args` misses cleanly.
        let mut stale_legacy = entry.clone();
        stale_legacy.cache_key = "stale_argfile_key".to_string();
        stale_legacy.command = vec![
            "/jdk/bin/java".to_string(),
            format!("@{}", dir.path().join("rewind-deleted-1-0.args").display()),
            "dev.rewind.agent.RewindRunner".to_string(),
        ];
        fs::write(
            cache.entry_path("stale_argfile_key"),
            serde_json::to_vec_pretty(&stale_legacy).unwrap(),
        )
        .unwrap();
        assert!(cache.get("stale_argfile_key").is_none());
    }
}
