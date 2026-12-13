use crate::hash::feed_perturbations;
use crate::schema::{
    CanonicalEvent, EventKind, PerturbationConfig, RunStatus, RuntimeKind, StrategyKind,
};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Current on-disk JSON schema version for cached pass entries.
pub const CACHE_FORMAT_VERSION: u32 = 1;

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
    hasher.update(b"rewind-pass-cache-v1\0");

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
        let parsed: CachedPassResult = serde_json::from_str(&raw).ok()?;
        if parsed.format_version != CACHE_FORMAT_VERSION
            || parsed.cache_key != key
            || parsed.event_hash.trim().is_empty()
        {
            return None;
        }
        Some(parsed)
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

        let json = serde_json::to_vec_pretty(entry)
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
            f.sync_all()?;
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
        }
    }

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
        };

        cache.put(&entry).unwrap();
        assert!(cache.entry_path("abc123").is_file());
        assert_eq!(cache.get("abc123"), Some(entry.clone()));

        // Backward-compat: entries missing the 4 optional telemetry booleans deserialize with None
        let legacy_json = serde_json::json!({
            "formatVersion": CACHE_FORMAT_VERSION,
            "cacheKey": "legacy123",
            "eventHash": "sha256:deadbeef",
            "eventCount": 1,
            "steps": 1,
            "virtualTimeNs": 0,
            "cachedAtUtc": "2026-12-10T00:00:00Z"
        });
        fs::write(
            cache.entry_path("legacy123"),
            serde_json::to_vec(&legacy_json).unwrap(),
        )
        .unwrap();
        let legacy_loaded = cache.get("legacy123").unwrap();
        assert_eq!(legacy_loaded.target_entry, None);
        assert_eq!(legacy_loaded.assertion_entry, None);
        assert_eq!(legacy_loaded.causal_boundary_reached, None);
        assert_eq!(legacy_loaded.valid_completion, None);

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
}
