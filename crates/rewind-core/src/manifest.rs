use anyhow::{Context, Result};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

/// Canonical schema version identifier for serialized input manifests.
pub const MANIFEST_SCHEMA_VERSION: &str = "rewind-manifest/v1";

fn default_manifest_schema_version() -> String {
    MANIFEST_SCHEMA_VERSION.to_string()
}

#[derive(Deserialize)]
struct RawFileEntry {
    path: String,
    #[serde(default)]
    sha256: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum FilesReadRepr {
    Map(BTreeMap<String, Option<String>>),
    List(Vec<RawFileEntry>),
}

fn deserialize_files_read<'de, D>(
    deserializer: D,
) -> std::result::Result<BTreeMap<String, Option<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    match FilesReadRepr::deserialize(deserializer)? {
        FilesReadRepr::Map(map) => Ok(map),
        FilesReadRepr::List(entries) => Ok(entries
            .into_iter()
            .map(|entry| (entry.path, entry.sha256))
            .collect()),
    }
}

#[derive(Deserialize)]
struct RawClockReads {
    count: u64,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ClockReadsRepr {
    Count(u64),
    Object(RawClockReads),
}

fn deserialize_clock_reads<'de, D>(deserializer: D) -> std::result::Result<u64, D::Error>
where
    D: Deserializer<'de>,
{
    match ClockReadsRepr::deserialize(deserializer)? {
        ClockReadsRepr::Count(count) => Ok(count),
        ClockReadsRepr::Object(obj) => Ok(obj.count),
    }
}

#[derive(Deserialize)]
struct RawNetEndpoint {
    host: String,
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    direction: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum NetworkEndpointsRepr {
    Set(BTreeSet<String>),
    List(Vec<RawNetEndpoint>),
}

fn format_raw_net_endpoint(entry: RawNetEndpoint) -> String {
    let dir = entry.direction.as_deref().filter(|d| !d.is_empty());
    match (dir, entry.port) {
        (Some(dir), Some(port)) => format!("{dir}:{}:{port}", entry.host),
        (Some(dir), None) => format!("{dir}:{}", entry.host),
        (None, Some(port)) => format!("{}:{port}", entry.host),
        (None, None) => entry.host,
    }
}

fn deserialize_network_endpoints<'de, D>(
    deserializer: D,
) -> std::result::Result<BTreeSet<String>, D::Error>
where
    D: Deserializer<'de>,
{
    match NetworkEndpointsRepr::deserialize(deserializer)? {
        NetworkEndpointsRepr::Set(set) => Ok(set),
        NetworkEndpointsRepr::List(entries) => {
            Ok(entries.into_iter().map(format_raw_net_endpoint).collect())
        }
    }
}

#[derive(Deserialize)]
struct RawSubprocess {
    #[serde(default)]
    argv: Vec<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SubprocessesRepr {
    Set(BTreeSet<String>),
    List(Vec<RawSubprocess>),
}

fn deserialize_subprocesses<'de, D>(
    deserializer: D,
) -> std::result::Result<BTreeSet<String>, D::Error>
where
    D: Deserializer<'de>,
{
    match SubprocessesRepr::deserialize(deserializer)? {
        SubprocessesRepr::Set(set) => Ok(set),
        SubprocessesRepr::List(entries) => Ok(entries
            .into_iter()
            .map(|entry| {
                if entry.argv.is_empty() {
                    "(empty)".to_string()
                } else {
                    entry.argv.join(" ")
                }
            })
            .collect()),
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ModulesLoadedRepr {
    Map(BTreeMap<String, Option<String>>),
    List(Vec<String>),
}

fn deserialize_modules_loaded<'de, D>(
    deserializer: D,
) -> std::result::Result<BTreeMap<String, Option<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    match ModulesLoadedRepr::deserialize(deserializer)? {
        ModulesLoadedRepr::Map(map) => Ok(map),
        ModulesLoadedRepr::List(entries) => {
            Ok(entries.into_iter().map(|name| (name, None)).collect())
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CapabilitiesRepr {
    Map(BTreeMap<String, String>),
    List(Vec<String>),
}

fn deserialize_capabilities<'de, D>(
    deserializer: D,
) -> std::result::Result<BTreeMap<String, String>, D::Error>
where
    D: Deserializer<'de>,
{
    match CapabilitiesRepr::deserialize(deserializer)? {
        CapabilitiesRepr::Map(map) => Ok(map),
        CapabilitiesRepr::List(entries) => Ok(entries
            .into_iter()
            .map(|cap| (cap, "true".to_string()))
            .collect()),
    }
}

/// Recorded runtime inputs and side-effect capabilities observed during a run.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputManifest {
    #[serde(
        default = "default_manifest_schema_version",
        alias = "schema",
        alias = "schema_version"
    )]
    pub schema_version: String,
    #[serde(default, alias = "run_id", skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(
        default,
        alias = "files_read",
        deserialize_with = "deserialize_files_read",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub files_read: BTreeMap<String, Option<String>>,
    #[serde(
        default,
        alias = "env_read",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub env_read: BTreeMap<String, Option<String>>,
    #[serde(
        default,
        alias = "clock_reads",
        deserialize_with = "deserialize_clock_reads"
    )]
    pub clock_reads: u64,
    #[serde(default, alias = "entropy_reads")]
    pub entropy_reads: u64,
    #[serde(
        default,
        alias = "network_endpoints",
        deserialize_with = "deserialize_network_endpoints",
        skip_serializing_if = "BTreeSet::is_empty"
    )]
    pub network_endpoints: BTreeSet<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_subprocesses",
        skip_serializing_if = "BTreeSet::is_empty"
    )]
    pub subprocesses: BTreeSet<String>,
    #[serde(
        default,
        alias = "modules_loaded",
        deserialize_with = "deserialize_modules_loaded",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub modules_loaded: BTreeMap<String, Option<String>>,
    #[serde(
        default,
        deserialize_with = "deserialize_capabilities",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub capabilities: BTreeMap<String, String>,
    #[serde(
        default,
        rename = "classesLoaded",
        alias = "classes_loaded",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub classes_loaded: Vec<String>,
}

impl Default for InputManifest {
    fn default() -> Self {
        Self {
            schema_version: default_manifest_schema_version(),
            run_id: None,
            files_read: BTreeMap::new(),
            env_read: BTreeMap::new(),
            clock_reads: 0,
            entropy_reads: 0,
            network_endpoints: BTreeSet::new(),
            subprocesses: BTreeSet::new(),
            modules_loaded: BTreeMap::new(),
            capabilities: BTreeMap::new(),
            classes_loaded: Vec::new(),
        }
    }
}

impl InputManifest {
    /// Construct an empty `InputManifest` initialized with `MANIFEST_SCHEMA_VERSION`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Read and deserialize an `InputManifest` from a JSON file.
    pub fn read_from_file(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read input manifest {}", path.display()))?;
        serde_json::from_str(&raw)
            .with_context(|| format!("failed to parse input manifest {}", path.display()))
    }

    /// Serialize and write this `InputManifest` as pretty-printed JSON, creating parent dirs if needed.
    pub fn write_to_file(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).with_context(|| {
                    format!(
                        "failed to create parent directory {} for input manifest",
                        parent.display()
                    )
                })?;
            }
        }
        let json = serde_json::to_string_pretty(self)
            .context("failed to serialize input manifest to JSON")?;
        fs::write(path, json)
            .with_context(|| format!("failed to write input manifest {}", path.display()))
    }
}

/// Differing values for a shared key across two manifests.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManifestValueDiff<T> {
    pub a: T,
    pub b: T,
}

/// Key-by-key diff between two string-keyed maps in a manifest.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManifestMapDiff<T> {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub only_in_a: BTreeMap<String, T>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub only_in_b: BTreeMap<String, T>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub changed: BTreeMap<String, ManifestValueDiff<T>>,
}

impl<T> ManifestMapDiff<T> {
    /// Returns `true` when there are no added, removed, or modified entries.
    pub fn is_empty(&self) -> bool {
        self.only_in_a.is_empty() && self.only_in_b.is_empty() && self.changed.is_empty()
    }
}

/// Set difference between two string sets in a manifest.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManifestSetDiff {
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub only_in_a: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub only_in_b: BTreeSet<String>,
}

impl ManifestSetDiff {
    /// Returns `true` when both sets are identical.
    pub fn is_empty(&self) -> bool {
        self.only_in_a.is_empty() && self.only_in_b.is_empty()
    }
}

/// Difference between two scalar event counters in a manifest.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManifestCountDiff {
    pub a: u64,
    pub b: u64,
    pub delta: i128,
}

impl ManifestCountDiff {
    /// Returns `true` when the two counts differ.
    pub fn is_changed(&self) -> bool {
        self.a != self.b
    }
}

/// Structural diff across all 8 input-tracking fields of two `InputManifest` records.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManifestDiff {
    pub files_read: ManifestMapDiff<Option<String>>,
    pub env_read: ManifestMapDiff<Option<String>>,
    pub clock_reads: ManifestCountDiff,
    pub entropy_reads: ManifestCountDiff,
    pub network_endpoints: ManifestSetDiff,
    pub subprocesses: ManifestSetDiff,
    pub modules_loaded: ManifestMapDiff<Option<String>>,
    pub capabilities: ManifestMapDiff<String>,
}

impl ManifestDiff {
    /// Returns `true` when all 8 tracked manifest fields match between `a` and `b`.
    pub fn is_empty(&self) -> bool {
        self.files_read.is_empty()
            && self.env_read.is_empty()
            && !self.clock_reads.is_changed()
            && !self.entropy_reads.is_changed()
            && self.network_endpoints.is_empty()
            && self.subprocesses.is_empty()
            && self.modules_loaded.is_empty()
            && self.capabilities.is_empty()
    }
}

fn diff_maps<T: Clone + Eq>(
    a: &BTreeMap<String, T>,
    b: &BTreeMap<String, T>,
) -> ManifestMapDiff<T> {
    let mut only_in_a = BTreeMap::new();
    let mut only_in_b = BTreeMap::new();
    let mut changed = BTreeMap::new();

    for (k, va) in a {
        match b.get(k) {
            None => {
                only_in_a.insert(k.clone(), va.clone());
            }
            Some(vb) if va != vb => {
                changed.insert(
                    k.clone(),
                    ManifestValueDiff {
                        a: va.clone(),
                        b: vb.clone(),
                    },
                );
            }
            Some(_) => {}
        }
    }

    for (k, vb) in b {
        if !a.contains_key(k) {
            only_in_b.insert(k.clone(), vb.clone());
        }
    }

    ManifestMapDiff {
        only_in_a,
        only_in_b,
        changed,
    }
}

fn diff_sets(a: &BTreeSet<String>, b: &BTreeSet<String>) -> ManifestSetDiff {
    ManifestSetDiff {
        only_in_a: a.difference(b).cloned().collect(),
        only_in_b: b.difference(a).cloned().collect(),
    }
}

fn diff_counts(a: u64, b: u64) -> ManifestCountDiff {
    ManifestCountDiff {
        a,
        b,
        delta: i128::from(b) - i128::from(a),
    }
}

/// Compute a field-by-field diff between two `InputManifest` snapshots.
pub fn diff_manifests(a: &InputManifest, b: &InputManifest) -> ManifestDiff {
    ManifestDiff {
        files_read: diff_maps(&a.files_read, &b.files_read),
        env_read: diff_maps(&a.env_read, &b.env_read),
        clock_reads: diff_counts(a.clock_reads, b.clock_reads),
        entropy_reads: diff_counts(a.entropy_reads, b.entropy_reads),
        network_endpoints: diff_sets(&a.network_endpoints, &b.network_endpoints),
        subprocesses: diff_sets(&a.subprocesses, &b.subprocesses),
        modules_loaded: diff_maps(&a.modules_loaded, &b.modules_loaded),
        capabilities: diff_maps(&a.capabilities, &b.capabilities),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn input_manifest_default_schema_version_and_serde_roundtrip() {
        let empty = InputManifest::new();
        assert_eq!(empty.schema_version, MANIFEST_SCHEMA_VERSION);
        assert_eq!(empty, InputManifest::default());

        // Minimal JSON without schemaVersion falls back to rewind-manifest/v1.
        let decoded_minimal: InputManifest = serde_json::from_str("{}").unwrap();
        assert_eq!(decoded_minimal.schema_version, "rewind-manifest/v1");
        assert_eq!(decoded_minimal.clock_reads, 0);
        assert_eq!(decoded_minimal.entropy_reads, 0);
        assert!(decoded_minimal.files_read.is_empty());

        let mut full = InputManifest::new();
        full.run_id = Some("abcd1234".to_string());
        full.files_read
            .insert("config.json".to_string(), Some("sha256:aa".to_string()));
        full.files_read.insert("missing.txt".to_string(), None);
        full.env_read
            .insert("APP_MODE".to_string(), Some("test".to_string()));
        full.env_read.insert("UNSET_VAR".to_string(), None);
        full.clock_reads = 7;
        full.entropy_reads = 3;
        full.network_endpoints
            .insert("127.0.0.1:8080".to_string());
        full.subprocesses.insert("/usr/bin/env".to_string());
        full.modules_loaded
            .insert("json".to_string(), Some("stdlib".to_string()));
        full.capabilities
            .insert("fs".to_string(), "read-only".to_string());

        let json_val = serde_json::to_value(&full).unwrap();
        assert_eq!(json_val["schemaVersion"], "rewind-manifest/v1");
        assert_eq!(json_val["runId"], "abcd1234");
        assert_eq!(json_val["clockReads"], 7);
        assert_eq!(json_val["entropyReads"], 3);

        let dir = tempdir().unwrap();
        let path = dir.path().join("nested/manifest.json");
        full.write_to_file(&path).unwrap();
        let reread = InputManifest::read_from_file(&path).unwrap();
        assert_eq!(reread, full);
    }

    #[test]
    fn diff_manifests_covers_all_eight_fields() {
        let mut a = InputManifest::new();
        a.files_read
            .insert("shared.txt".to_string(), Some("h1".to_string()));
        a.files_read
            .insert("changed.txt".to_string(), Some("old".to_string()));
        a.files_read.insert("only_a.txt".to_string(), None);

        a.env_read
            .insert("SHARED".to_string(), Some("1".to_string()));
        a.env_read
            .insert("CHANGED".to_string(), Some("alpha".to_string()));
        a.env_read.insert("ONLY_A".to_string(), Some("x".to_string()));

        a.clock_reads = 5;
        a.entropy_reads = 2;

        a.network_endpoints.insert("shared:80".to_string());
        a.network_endpoints.insert("old:443".to_string());

        a.subprocesses.insert("shared-cmd".to_string());
        a.subprocesses.insert("old-cmd".to_string());

        a.modules_loaded
            .insert("mod_shared".to_string(), Some("1.0".to_string()));
        a.modules_loaded
            .insert("mod_changed".to_string(), Some("1.0".to_string()));
        a.modules_loaded.insert("mod_a".to_string(), None);

        a.capabilities
            .insert("clock".to_string(), "virtual".to_string());
        a.capabilities
            .insert("net".to_string(), "blocked".to_string());
        a.capabilities
            .insert("legacy".to_string(), "enabled".to_string());

        let mut b = InputManifest::new();
        b.files_read
            .insert("shared.txt".to_string(), Some("h1".to_string()));
        b.files_read
            .insert("changed.txt".to_string(), Some("new".to_string()));
        b.files_read
            .insert("only_b.txt".to_string(), Some("hb".to_string()));

        b.env_read
            .insert("SHARED".to_string(), Some("1".to_string()));
        b.env_read.insert("CHANGED".to_string(), None);
        b.env_read.insert("ONLY_B".to_string(), Some("y".to_string()));

        b.clock_reads = 3;
        b.entropy_reads = 10;

        b.network_endpoints.insert("shared:80".to_string());
        b.network_endpoints.insert("new:8443".to_string());

        b.subprocesses.insert("shared-cmd".to_string());
        b.subprocesses.insert("new-cmd".to_string());

        b.modules_loaded
            .insert("mod_shared".to_string(), Some("1.0".to_string()));
        b.modules_loaded
            .insert("mod_changed".to_string(), Some("2.0".to_string()));
        b.modules_loaded
            .insert("mod_b".to_string(), Some("0.1".to_string()));

        b.capabilities
            .insert("clock".to_string(), "virtual".to_string());
        b.capabilities
            .insert("net".to_string(), "recorded".to_string());
        b.capabilities
            .insert("fs".to_string(), "hermetic".to_string());

        assert!(diff_manifests(&a, &a).is_empty());

        let diff = diff_manifests(&a, &b);
        assert!(!diff.is_empty());

        assert_eq!(diff.files_read.only_in_a.get("only_a.txt"), Some(&None));
        assert_eq!(
            diff.files_read.only_in_b.get("only_b.txt"),
            Some(&Some("hb".to_string()))
        );
        assert_eq!(
            diff.files_read.changed.get("changed.txt"),
            Some(&ManifestValueDiff {
                a: Some("old".to_string()),
                b: Some("new".to_string()),
            })
        );
        assert!(!diff.files_read.changed.contains_key("shared.txt"));

        assert_eq!(
            diff.env_read.only_in_a.get("ONLY_A"),
            Some(&Some("x".to_string()))
        );
        assert_eq!(
            diff.env_read.only_in_b.get("ONLY_B"),
            Some(&Some("y".to_string()))
        );
        assert_eq!(
            diff.env_read.changed.get("CHANGED"),
            Some(&ManifestValueDiff {
                a: Some("alpha".to_string()),
                b: None,
            })
        );

        assert_eq!(
            diff.clock_reads,
            ManifestCountDiff {
                a: 5,
                b: 3,
                delta: -2,
            }
        );
        assert_eq!(
            diff.entropy_reads,
            ManifestCountDiff {
                a: 2,
                b: 10,
                delta: 8,
            }
        );

        assert_eq!(
            diff.network_endpoints.only_in_a,
            BTreeSet::from(["old:443".to_string()])
        );
        assert_eq!(
            diff.network_endpoints.only_in_b,
            BTreeSet::from(["new:8443".to_string()])
        );

        assert_eq!(
            diff.subprocesses.only_in_a,
            BTreeSet::from(["old-cmd".to_string()])
        );
        assert_eq!(
            diff.subprocesses.only_in_b,
            BTreeSet::from(["new-cmd".to_string()])
        );

        assert_eq!(diff.modules_loaded.only_in_a.get("mod_a"), Some(&None));
        assert_eq!(
            diff.modules_loaded.only_in_b.get("mod_b"),
            Some(&Some("0.1".to_string()))
        );
        assert_eq!(
            diff.modules_loaded.changed.get("mod_changed"),
            Some(&ManifestValueDiff {
                a: Some("1.0".to_string()),
                b: Some("2.0".to_string()),
            })
        );

        assert_eq!(
            diff.capabilities.only_in_a.get("legacy"),
            Some(&"enabled".to_string())
        );
        assert_eq!(
            diff.capabilities.only_in_b.get("fs"),
            Some(&"hermetic".to_string())
        );
        assert_eq!(
            diff.capabilities.changed.get("net"),
            Some(&ManifestValueDiff {
                a: "blocked".to_string(),
                b: "recorded".to_string(),
            })
        );
    }

    #[test]
    fn parses_python_manifest_recorder_v1_payload_and_diffs_hosts() {
        let python_a = r#"{
          "schema": "rewind-manifest/v1",
          "run_id": "py-run-001",
          "files_read": [
            {"path": "config/settings.json", "sha256": "deadbeef", "size": 42},
            {"path": "data/input.csv", "sha256": null, "size": 0}
          ],
          "env_read": {
            "APP_ENV": "staging",
            "FEATURE_X": null
          },
          "clock_reads": {
            "count": 2,
            "apis": ["time.time"]
          },
          "entropy_reads": 4,
          "network_endpoints": [
            {"host": "127.0.0.1", "port": 8080, "direction": "bind", "loopback_owned_by_tree": true},
            {"host": "api.alpha.internal", "port": 443, "direction": "connect", "loopback_owned_by_tree": false},
            {"host": "unix.sock", "port": null, "direction": "connect"},
            {"host": "metrics.internal", "port": 9090}
          ],
          "subprocesses": [
            {"argv": ["python3", "-m", "http.server"], "cwd": ".", "exit_code": 0},
            {"argv": [], "cwd": ".", "exit_code": null}
          ],
          "modules_loaded": ["app.main", "app.config"],
          "capabilities": ["exec:python3", "net:external", "net:loopback"]
        }"#;

        let python_b = r#"{
          "schema_version": "rewind-manifest/v1",
          "run_id": "py-run-002",
          "files_read": [
            {"path": "config/settings.json", "sha256": "cafebabe", "size": 44}
          ],
          "env_read": {
            "APP_ENV": "prod"
          },
          "clock_reads": {
            "count": 5,
            "apis": ["time.monotonic", "time.time"]
          },
          "entropy_reads": 4,
          "network_endpoints": [
            {"host": "127.0.0.1", "port": 8080, "direction": "bind", "loopback_owned_by_tree": true},
            {"host": "api.beta.internal", "port": 8443, "direction": "connect", "loopback_owned_by_tree": false}
          ],
          "subprocesses": [
            {"argv": ["python3", "-m", "http.server"], "cwd": ".", "exit_code": 0}
          ],
          "modules_loaded": ["app.main", "app.routes"],
          "capabilities": ["exec:python3", "fs:outside_project", "net:external", "net:loopback"]
        }"#;

        let manifest_a: InputManifest = serde_json::from_str(python_a).unwrap();
        let manifest_b: InputManifest = serde_json::from_str(python_b).unwrap();

        assert_eq!(manifest_a.schema_version, "rewind-manifest/v1");
        assert_eq!(manifest_a.run_id.as_deref(), Some("py-run-001"));
        assert_eq!(
            manifest_a.files_read.get("config/settings.json"),
            Some(&Some("deadbeef".to_string()))
        );
        assert_eq!(manifest_a.files_read.get("data/input.csv"), Some(&None));
        assert_eq!(
            manifest_a.env_read.get("APP_ENV"),
            Some(&Some("staging".to_string()))
        );
        assert_eq!(manifest_a.clock_reads, 2);
        assert_eq!(manifest_a.entropy_reads, 4);
        assert_eq!(
            manifest_a.network_endpoints,
            BTreeSet::from([
                "bind:127.0.0.1:8080".to_string(),
                "connect:api.alpha.internal:443".to_string(),
                "connect:unix.sock".to_string(),
                "metrics.internal:9090".to_string(),
            ])
        );
        assert_eq!(
            manifest_a.subprocesses,
            BTreeSet::from(["(empty)".to_string(), "python3 -m http.server".to_string()])
        );
        assert_eq!(
            manifest_a.modules_loaded,
            BTreeMap::from([
                ("app.config".to_string(), None),
                ("app.main".to_string(), None),
            ])
        );
        assert_eq!(
            manifest_a.capabilities,
            BTreeMap::from([
                ("exec:python3".to_string(), "true".to_string()),
                ("net:external".to_string(), "true".to_string()),
                ("net:loopback".to_string(), "true".to_string()),
            ])
        );

        // Re-serializing produces canonical Rust camelCase JSON that roundtrips cleanly.
        let serialized_a = serde_json::to_value(&manifest_a).unwrap();
        assert_eq!(serialized_a["schemaVersion"], "rewind-manifest/v1");
        assert_eq!(serialized_a["runId"], "py-run-001");
        assert_eq!(serialized_a["clockReads"], 2);
        let roundtrip_a: InputManifest = serde_json::from_value(serialized_a).unwrap();
        assert_eq!(roundtrip_a, manifest_a);

        let diff = diff_manifests(&manifest_a, &manifest_b);
        assert!(!diff.is_empty());
        assert_eq!(
            diff.network_endpoints.only_in_a,
            BTreeSet::from([
                "connect:api.alpha.internal:443".to_string(),
                "connect:unix.sock".to_string(),
                "metrics.internal:9090".to_string(),
            ])
        );
        assert_eq!(
            diff.network_endpoints.only_in_b,
            BTreeSet::from(["connect:api.beta.internal:8443".to_string()])
        );
        assert_eq!(
            diff.files_read.changed.get("config/settings.json"),
            Some(&ManifestValueDiff {
                a: Some("deadbeef".to_string()),
                b: Some("cafebabe".to_string()),
            })
        );
        assert_eq!(diff.files_read.only_in_a.get("data/input.csv"), Some(&None));
        assert_eq!(
            diff.clock_reads,
            ManifestCountDiff {
                a: 2,
                b: 5,
                delta: 3,
            }
        );
        assert!(!diff.entropy_reads.is_changed());
        assert_eq!(
            diff.subprocesses.only_in_a,
            BTreeSet::from(["(empty)".to_string()])
        );
        assert_eq!(diff.modules_loaded.only_in_a.get("app.config"), Some(&None));
        assert_eq!(diff.modules_loaded.only_in_b.get("app.routes"), Some(&None));
        assert_eq!(
            diff.capabilities.only_in_b.get("fs:outside_project"),
            Some(&"true".to_string())
        );
    }

    #[test]
    fn classes_loaded_camel_and_snake_case_roundtrip() {
        let java_json = r#"{
            "schemaVersion": "rewind-manifest/v1",
            "classesLoaded": ["com.example.App", "com.example.Service"]
        }"#;
        let parsed: InputManifest = serde_json::from_str(java_json).unwrap();
        assert_eq!(
            parsed.classes_loaded,
            vec!["com.example.App".to_string(), "com.example.Service".to_string()]
        );
        let serialized = serde_json::to_value(&parsed).unwrap();
        assert_eq!(
            serialized["classesLoaded"],
            serde_json::json!(["com.example.App", "com.example.Service"])
        );
        assert!(serialized.get("classes_loaded").is_none());

        let snake_json = r#"{"classes_loaded":["org.example.Helper"]}"#;
        let parsed_snake: InputManifest = serde_json::from_str(snake_json).unwrap();
        assert_eq!(
            parsed_snake.classes_loaded,
            vec!["org.example.Helper".to_string()]
        );

        let empty_serialized = serde_json::to_value(&InputManifest::new()).unwrap();
        assert!(empty_serialized.get("classesLoaded").is_none());
    }
}
