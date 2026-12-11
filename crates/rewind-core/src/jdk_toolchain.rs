//! Hermetic multi-vendor GPLv2+CE JDK toolchain manager (Bazel `remotejdk`-inspired).
//!
//! Supports resolving, downloading, fail-closed SHA-256 verifying, extracting,
//! and caching JDK distributions from multiple upstream OpenJDK vendors across
//! macOS and Linux (`arm64` / `x64`).

use anyhow::{anyhow, bail, Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::cmp::Reverse;
use std::fmt;
use std::fs::{self, File};
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::FromStr;
use walkdir::WalkDir;

/// Supported JDK feature/LTS major versions across the multi-vendor matrix.
pub const SUPPORTED_JDK_VERSIONS: &[u16] = &[8, 11, 17, 19, 21, 25];

/// Manifest file written inside each cached toolchain root after SHA-256 verification.
pub const JDK_MANIFEST_FILENAME: &str = ".rewind-jdk-manifest.json";

/// License identifier shared across all supported OpenJDK distributions.
const GPL_V2_CE_LICENSE: &str = "GPLv2+CE";

/// Supported hermetic OpenJDK toolchain vendors.
#[derive(
    Serialize, Deserialize, Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Default,
)]
#[serde(rename_all = "kebab-case")]
pub enum JdkVendor {
    /// Eclipse Temurin / Adoptium — default for standard runs.
    #[default]
    Temurin,
    /// Azul Zulu OpenJDK.
    Zulu,
    /// Azul Zulu OpenJDK with CRaC (`jdk.crac`) — default for CRIU/CRaC Linux snapshots.
    ZuluCrac,
    /// Microsoft Build of OpenJDK.
    Microsoft,
    /// Amazon Corretto.
    Corretto,
    /// Upstream OpenJDK (`jdk.java.net`).
    Openjdk,
}

const ALL_JDK_VENDORS: &[JdkVendor] = &[
    JdkVendor::Temurin,
    JdkVendor::Zulu,
    JdkVendor::ZuluCrac,
    JdkVendor::Microsoft,
    JdkVendor::Corretto,
    JdkVendor::Openjdk,
];

impl JdkVendor {
    /// Returns all supported JDK vendors in canonical priority order.
    pub fn all() -> &'static [JdkVendor] {
        ALL_JDK_VENDORS
    }

    /// Canonical CLI/cache identifier for this vendor.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Temurin => "temurin",
            Self::Zulu => "zulu",
            Self::ZuluCrac => "zulu-crac",
            Self::Microsoft => "microsoft",
            Self::Corretto => "corretto",
            Self::Openjdk => "openjdk",
        }
    }

    /// Human-readable vendor distribution name.
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Temurin => "Eclipse Temurin (Adoptium)",
            Self::Zulu => "Azul Zulu OpenJDK",
            Self::ZuluCrac => "Azul Zulu OpenJDK (CRaC)",
            Self::Microsoft => "Microsoft Build of OpenJDK",
            Self::Corretto => "Amazon Corretto",
            Self::Openjdk => "Upstream OpenJDK (jdk.java.net)",
        }
    }

    /// SPDX-style license note (`"GPLv2+CE"`).
    pub fn license_note(self) -> &'static str {
        GPL_V2_CE_LICENSE
    }

    /// Parse a vendor name (case-insensitive).
    pub fn from_str_name(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "temurin" | "adoptium" | "eclipse-temurin" => Some(Self::Temurin),
            "zulu" | "azul" => Some(Self::Zulu),
            "zulu-crac" | "zulu_crac" | "crac" => Some(Self::ZuluCrac),
            "microsoft" | "ms" => Some(Self::Microsoft),
            "corretto" | "amazon-corretto" => Some(Self::Corretto),
            "openjdk" | "upstream" => Some(Self::Openjdk),
            _ => None,
        }
    }
}

impl fmt::Display for JdkVendor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for JdkVendor {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::from_str_name(s).ok_or_else(|| {
            anyhow!(
                "unsupported JDK vendor '{}'; supported vendors: temurin, zulu, zulu-crac, microsoft, corretto, openjdk",
                s.trim()
            )
        })
    }
}

/// Target operating system for a JDK toolchain.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
#[serde(rename_all = "kebab-case")]
pub enum JdkOs {
    Macos,
    Linux,
}

impl JdkOs {
    /// Detect the current host operating system (`Macos` on macOS, `Linux` otherwise).
    pub fn host_default() -> Self {
        if cfg!(target_os = "macos") {
            Self::Macos
        } else {
            Self::Linux
        }
    }

    /// Canonical string name (`"macos"` or `"linux"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Macos => "macos",
            Self::Linux => "linux",
        }
    }

    /// Parse an OS name (case-insensitive; accepts `"darwin"` -> `Macos`).
    pub fn from_str_name(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "macos" | "darwin" | "mac" => Some(Self::Macos),
            "linux" => Some(Self::Linux),
            _ => None,
        }
    }
}

impl fmt::Display for JdkOs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for JdkOs {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::from_str_name(s).ok_or_else(|| {
            anyhow!(
                "unsupported JDK OS '{}'; supported: macos (darwin), linux",
                s.trim()
            )
        })
    }
}

/// Target CPU architecture for a JDK toolchain.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
#[serde(rename_all = "kebab-case")]
pub enum JdkArch {
    Arm64,
    X64,
}

impl JdkArch {
    /// Detect the current host CPU architecture (`Arm64` on aarch64, `X64` otherwise).
    pub fn host_default() -> Self {
        if cfg!(target_arch = "aarch64") {
            Self::Arm64
        } else {
            Self::X64
        }
    }

    /// Canonical string name (`"arm64"` or `"x64"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Arm64 => "arm64",
            Self::X64 => "x64",
        }
    }

    /// Parse an architecture name (case-insensitive; accepts `"aarch64"`, `"x86_64"`, `"amd64"`).
    pub fn from_str_name(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "arm64" | "aarch64" => Some(Self::Arm64),
            "x64" | "x86_64" | "amd64" => Some(Self::X64),
            _ => None,
        }
    }
}

impl fmt::Display for JdkArch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for JdkArch {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::from_str_name(s).ok_or_else(|| {
            anyhow!(
                "unsupported JDK arch '{}'; supported: arm64 (aarch64), x64 (x86_64, amd64)",
                s.trim()
            )
        })
    }
}

/// Validate that `version` is in [`SUPPORTED_JDK_VERSIONS`].
pub fn validate_jdk_version(version: u16) -> Result<()> {
    if SUPPORTED_JDK_VERSIONS.contains(&version) {
        Ok(())
    } else {
        let supported = SUPPORTED_JDK_VERSIONS
            .iter()
            .map(u16::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        bail!("unsupported JDK version {version}; supported versions: {supported}")
    }
}

/// Full coordinates identifying a hermetic JDK distribution.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct JdkSpec {
    pub vendor: JdkVendor,
    pub version: u16,
    pub os: JdkOs,
    pub arch: JdkArch,
}

impl JdkSpec {
    /// Construct a new [`JdkSpec`].
    pub fn new(vendor: JdkVendor, version: u16, os: JdkOs, arch: JdkArch) -> Self {
        Self {
            vendor,
            version,
            os,
            arch,
        }
    }

    /// Canonical cache directory key `"{vendor}-{version}-{os}-{arch}"`.
    pub fn cache_key(&self) -> String {
        format!("{}-{}-{}-{}", self.vendor, self.version, self.os, self.arch)
    }

    /// Validate vendor, version, OS, and architecture compatibility rules.
    pub fn validate(&self) -> Result<()> {
        validate_jdk_version(self.version)?;

        match self.vendor {
            JdkVendor::Temurin => {
                if self.version == 8 && self.os == JdkOs::Macos && self.arch == JdkArch::Arm64 {
                    bail!(
                        "Temurin does not provide JDK 8 builds for macos-arm64; use --vendor zulu or --arch x64"
                    );
                }
                Ok(())
            }
            JdkVendor::Zulu => Ok(()),
            JdkVendor::ZuluCrac => {
                if self.os != JdkOs::Linux || !matches!(self.version, 17 | 21 | 25) {
                    bail!(
                        "zulu-crac requires Linux (CRIU kernel checkpoint/restore) and JDK 17, 21, or 25 (got {}-{} on {}-{}); use --os linux with version 17/21/25 or --vendor zulu",
                        self.vendor,
                        self.version,
                        self.os,
                        self.arch
                    );
                }
                Ok(())
            }
            JdkVendor::Microsoft => {
                if matches!(self.version, 8 | 19) {
                    bail!(
                        "Microsoft Build of OpenJDK only supports LTS versions 11, 17, 21, 25 (got JDK {}); use --vendor temurin or --vendor zulu",
                        self.version
                    );
                }
                Ok(())
            }
            JdkVendor::Corretto => {
                if self.version == 19 {
                    bail!(
                        "Amazon Corretto does not publish JDK 19 (supported: 8, 11, 17, 21, 25); use --vendor temurin or --vendor openjdk"
                    );
                }
                if self.version == 8 && self.os == JdkOs::Macos && self.arch == JdkArch::Arm64 {
                    bail!(
                        "Amazon Corretto JDK 8 is not available for macos-arm64; use --vendor zulu or --arch x64"
                    );
                }
                Ok(())
            }
            JdkVendor::Openjdk => {
                if self.version == 8 {
                    bail!(
                        "Upstream OpenJDK (jdk.java.net) does not publish JDK 8 archives; use --vendor temurin or --vendor zulu"
                    );
                }
                if self.version == 11 && self.arch == JdkArch::Arm64 {
                    bail!(
                        "Upstream OpenJDK 11 on jdk.java.net is only available for x64 (got {}-{}); use --vendor temurin or --vendor zulu for arm64",
                        self.os,
                        self.arch
                    );
                }
                Ok(())
            }
        }
    }
}

/// Entry in the multi-vendor JDK toolchain compatibility and cache matrix.
#[derive(Serialize, Deserialize, Clone, Debug, Eq, PartialEq)]
pub struct JdkMatrixEntry {
    pub vendor: JdkVendor,
    pub version: u16,
    pub os: JdkOs,
    pub arch: JdkArch,
    pub cache_key: String,
    pub supported: bool,
    pub cached: bool,
    pub note: String,
}

/// Enumerate all `(vendor, version, os, arch)` combinations with support and cache status.
pub fn matrix_catalog(toolchains_root: &Path) -> Vec<JdkMatrixEntry> {
    let mut entries = Vec::with_capacity(
        JdkVendor::all().len() * SUPPORTED_JDK_VERSIONS.len() * 2 * 2,
    );

    for &vendor in JdkVendor::all() {
        for &version in SUPPORTED_JDK_VERSIONS {
            for os in [JdkOs::Macos, JdkOs::Linux] {
                for arch in [JdkArch::Arm64, JdkArch::X64] {
                    let spec = JdkSpec::new(vendor, version, os, arch);
                    let cache_key = spec.cache_key();
                    match spec.validate() {
                        Ok(()) => {
                            let cached = cached_toolchain(toolchains_root, &spec)
                                .ok()
                                .flatten()
                                .is_some();
                            let note = if vendor == JdkVendor::ZuluCrac {
                                format!(
                                    "{} CRaC snapshot runtime ({})",
                                    vendor.display_name(),
                                    vendor.license_note()
                                )
                            } else {
                                format!(
                                    "{} ({})",
                                    vendor.display_name(),
                                    vendor.license_note()
                                )
                            };
                            entries.push(JdkMatrixEntry {
                                vendor,
                                version,
                                os,
                                arch,
                                cache_key,
                                supported: true,
                                cached,
                                note,
                            });
                        }
                        Err(err) => {
                            entries.push(JdkMatrixEntry {
                                vendor,
                                version,
                                os,
                                arch,
                                cache_key,
                                supported: false,
                                cached: false,
                                note: err.to_string(),
                            });
                        }
                    }
                }
            }
        }
    }

    entries
}

/// Typed error returned when a downloaded JDK archive fails SHA-256 verification.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JdkChecksumMismatch {
    pub vendor: JdkVendor,
    pub version: u16,
    pub os: JdkOs,
    pub arch: JdkArch,
    pub expected_sha256: String,
    pub actual_sha256: String,
    pub source_url: String,
}

impl fmt::Display for JdkChecksumMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "SHA-256 mismatch for {}-{}-{}-{} from {}: expected {}, actual {}",
            self.vendor,
            self.version,
            self.os,
            self.arch,
            self.source_url,
            self.expected_sha256,
            self.actual_sha256
        )
    }
}

impl std::error::Error for JdkChecksumMismatch {}

/// Network transport abstraction for fetching vendor metadata and downloading JDK archives.
pub trait JdkTransport: Send + Sync {
    /// Fetch a UTF-8 text document (API JSON, HTML index, or `.sha256` file) from `url`.
    fn fetch_text(&self, url: &str) -> Result<String>;

    /// Download the binary archive at `url` into `dest`.
    fn download_file(&self, url: &str, dest: &Path) -> Result<()>;
}

/// Default [`JdkTransport`] backed by the system `curl -fsSL` binary.
#[derive(Clone, Copy, Debug, Default)]
pub struct CurlJdkTransport;

impl JdkTransport for CurlJdkTransport {
    fn fetch_text(&self, url: &str) -> Result<String> {
        let output = Command::new("curl")
            .args(["-fsSL", "--retry", "3", "--connect-timeout", "20", url])
            .output()
            .with_context(|| format!("failed to invoke curl for {url}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!(
                "curl failed fetching {url} (status {:?}): {}",
                output.status.code(),
                stderr.trim()
            );
        }
        String::from_utf8(output.stdout)
            .with_context(|| format!("non-UTF-8 response body from {url}"))
    }

    fn download_file(&self, url: &str, dest: &Path) -> Result<()> {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!("failed to create download directory {}", parent.display())
            })?;
        }
        let output = Command::new("curl")
            .args(["-fsSL", "--retry", "3", "--connect-timeout", "20", "-o"])
            .arg(dest)
            .arg(url)
            .output()
            .with_context(|| format!("failed to invoke curl downloading {url}"))?;
        if !output.status.success() {
            let _ = fs::remove_file(dest);
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!(
                "curl failed downloading {url} to {} (status {:?}): {}",
                dest.display(),
                output.status.code(),
                stderr.trim()
            );
        }
        Ok(())
    }
}

/// Resolved download URL and verified expected SHA-256 digest for a [`JdkSpec`].
#[derive(Serialize, Deserialize, Clone, Debug, Eq, PartialEq)]
pub struct ResolvedJdkArtifact {
    pub spec: JdkSpec,
    pub download_url: String,
    pub expected_sha256: String,
    pub checksum_source: Option<String>,
}

/// Metadata persisted in `.rewind-jdk-manifest.json` at each cached toolchain root.
#[derive(Serialize, Deserialize, Clone, Debug, Eq, PartialEq)]
pub struct JdkManifest {
    pub vendor: JdkVendor,
    pub version: u16,
    pub os: JdkOs,
    pub arch: JdkArch,
    pub sha256: String,
    pub source_url: String,
    pub fetched_at_utc: String,
}

/// A verified, extracted JDK toolchain ready to run `java`.
#[derive(Serialize, Deserialize, Clone, Debug, Eq, PartialEq)]
pub struct CachedJdkToolchain {
    pub spec: JdkSpec,
    pub cache_key: String,
    pub root_dir: PathBuf,
    pub java_home: PathBuf,
    pub java_exe: PathBuf,
    pub manifest: JdkManifest,
}

/// Result of [`fetch_jdk_with_transport`] or [`fetch_jdk`].
#[derive(Serialize, Deserialize, Clone, Debug, Eq, PartialEq)]
pub struct JdkFetchOutcome {
    pub toolchain: CachedJdkToolchain,
    pub cache_hit: bool,
}

/// Parse a 64-hex-character SHA-256 digest from bare hex, `sha256sum` output, or `SHA256 (...) = ...`.
pub fn parse_sha256_digest(raw: &str) -> Result<String> {
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(first_tok) = trimmed.split_whitespace().next() {
            if is_sha256_hex(first_tok) {
                return Ok(first_tok.to_ascii_lowercase());
            }
        }
        if let Some((_, rhs)) = trimmed.split_once('=') {
            let candidate = rhs.trim();
            if is_sha256_hex(candidate) {
                return Ok(candidate.to_ascii_lowercase());
            }
        }
        break;
    }
    bail!("missing or invalid 64-character SHA-256 digest")
}

fn is_sha256_hex(token: &str) -> bool {
    token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit())
}

fn fetch_and_parse_sha256(
    transport: &dyn JdkTransport,
    checksum_url: &str,
    spec: &JdkSpec,
) -> Result<String> {
    let raw = transport.fetch_text(checksum_url).with_context(|| {
        format!(
            "failed to fetch SHA-256 checksum for {} from {}",
            spec.cache_key(),
            checksum_url
        )
    })?;
    parse_sha256_digest(&raw).with_context(|| {
        format!(
            "invalid SHA-256 checksum payload for {} at {}",
            spec.cache_key(),
            checksum_url
        )
    })
}

/// Resolve the upstream binary download URL and expected SHA-256 digest for `spec`.
pub fn resolve_jdk_artifact(
    spec: &JdkSpec,
    transport: &dyn JdkTransport,
) -> Result<ResolvedJdkArtifact> {
    spec.validate()?;

    match spec.vendor {
        JdkVendor::Temurin => resolve_temurin(spec, transport),
        JdkVendor::Zulu => resolve_zulu(spec, transport, "jdk"),
        JdkVendor::ZuluCrac => resolve_zulu(spec, transport, "jdk_crac"),
        JdkVendor::Microsoft => resolve_microsoft(spec, transport),
        JdkVendor::Corretto => resolve_corretto(spec, transport),
        JdkVendor::Openjdk => resolve_openjdk(spec, transport),
    }
}

fn resolve_temurin(spec: &JdkSpec, transport: &dyn JdkTransport) -> Result<ResolvedJdkArtifact> {
    let os_api = match spec.os {
        JdkOs::Macos => "mac",
        JdkOs::Linux => "linux",
    };
    let arch_api = match spec.arch {
        JdkArch::Arm64 => "aarch64",
        JdkArch::X64 => "x64",
    };
    let api_url = format!(
        "https://api.adoptium.net/v3/assets/feature_releases/{}/ga?os={}&architecture={}&image_type=jdk&jvm_impl=hotspot&heap_size=normal&vendor=eclipse&page_size=1",
        spec.version, os_api, arch_api
    );

    let body = transport
        .fetch_text(&api_url)
        .with_context(|| format!("failed to query Adoptium API for {}", spec.cache_key()))?;
    let json: serde_json::Value = serde_json::from_str(&body)
        .with_context(|| format!("failed to parse Adoptium JSON response from {api_url}"))?;

    let release = match &json {
        serde_json::Value::Array(items) => items.first().ok_or_else(|| {
            anyhow!("Adoptium API returned empty release list for {}", spec.cache_key())
        })?,
        obj @ serde_json::Value::Object(_) => obj,
        _ => bail!("unexpected Adoptium API JSON structure from {api_url}"),
    };

    let package = release
        .get("binaries")
        .and_then(|b| b.as_array())
        .and_then(|arr| arr.first())
        .and_then(|bin| bin.get("package"))
        .ok_or_else(|| {
            anyhow!(
                "Adoptium API response missing binaries[0].package for {}",
                spec.cache_key()
            )
        })?;

    let download_url = package
        .get("link")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            anyhow!(
                "Adoptium API response missing binaries[0].package.link for {}",
                spec.cache_key()
            )
        })?
        .to_string();

    if let Some(inline_sum) = package.get("checksum").and_then(|v| v.as_str()) {
        if !inline_sum.trim().is_empty() {
            let expected_sha256 = parse_sha256_digest(inline_sum).with_context(|| {
                format!(
                    "Adoptium inline checksum invalid for {}",
                    spec.cache_key()
                )
            })?;
            return Ok(ResolvedJdkArtifact {
                spec: *spec,
                download_url,
                expected_sha256,
                checksum_source: Some(api_url),
            });
        }
    }

    let checksum_link = package
        .get("checksum_link")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            anyhow!(
                "Adoptium API response missing both checksum and checksum_link for {} (fail closed)",
                spec.cache_key()
            )
        })?;

    let expected_sha256 = fetch_and_parse_sha256(transport, checksum_link, spec)?;
    Ok(ResolvedJdkArtifact {
        spec: *spec,
        download_url,
        expected_sha256,
        checksum_source: Some(checksum_link.to_string()),
    })
}

fn resolve_zulu(
    spec: &JdkSpec,
    transport: &dyn JdkTransport,
    pkg_type: &str,
) -> Result<ResolvedJdkArtifact> {
    let arch_azul = match spec.arch {
        JdkArch::Arm64 => "aarch64",
        JdkArch::X64 => "amd64",
    };

    let is_crac = pkg_type == "jdk_crac";
    let os_candidates: &[&str] = match spec.os {
        JdkOs::Macos => &["macos"],
        JdkOs::Linux => &["linux"],
    };

    let mut last_err: Option<anyhow::Error> = None;
    for os_azul in os_candidates {
        let crac_param = if is_crac { "&crac_supported=true" } else { "" };
        let api_url = format!(
            "https://api.azul.com/metadata/v1/zulu/packages/?java_version={}&os={}&arch={}&java_package_type=jdk{}&archive_type=tar.gz&release_status=ga&availability_types=CA&latest=true",
            spec.version, os_azul, arch_azul, crac_param
        );
        let body = match transport.fetch_text(&api_url) {
            Ok(b) => b,
            Err(err) => {
                last_err = Some(err.context(format!(
                    "failed querying Azul metadata API for {}",
                    spec.cache_key()
                )));
                continue;
            }
        };
        let json: serde_json::Value = serde_json::from_str(&body)
            .with_context(|| format!("failed to parse Azul JSON response from {api_url}"))?;
        let Some(arr) = json.as_array().filter(|a| !a.is_empty()) else {
            last_err = Some(anyhow!(
                "Azul API returned no matching packages at {api_url} for {}",
                spec.cache_key()
            ));
            continue;
        };
        // Prefer standard glibc packages over musl on Linux.
        let pkg = arr
            .iter()
            .find(|p| {
                let name = p
                    .get("name")
                    .and_then(|v| v.as_str())
                    .or_else(|| p.get("download_url").and_then(|v| v.as_str()))
                    .unwrap_or("");
                !name.to_ascii_lowercase().contains("musl")
            })
            .unwrap_or(&arr[0]);

        let download_url = pkg
            .get("download_url")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                anyhow!(
                    "Azul API package missing download_url for {}",
                    spec.cache_key()
                )
            })?
            .to_string();

        let mut checksum_source = api_url.clone();
        let raw_hash_owned: Option<String> = pkg
            .get("sha256_hash")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .or_else(|| {
                let uuid = pkg
                    .get("package_uuid")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())?;
                let detail_url = format!(
                    "https://api.azul.com/metadata/v1/zulu/packages/{uuid}"
                );
                let detail_body = transport.fetch_text(&detail_url).ok()?;
                let detail_json: serde_json::Value = serde_json::from_str(&detail_body).ok()?;
                checksum_source = detail_url;
                detail_json
                    .get("sha256_hash")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
            });

        let raw_hash = raw_hash_owned.as_deref().ok_or_else(|| {
            anyhow!(
                "Azul API package missing sha256_hash for {} (fail closed)",
                spec.cache_key()
            )
        })?;

        let expected_sha256 = parse_sha256_digest(raw_hash).with_context(|| {
            format!("Azul API returned invalid sha256_hash for {}", spec.cache_key())
        })?;

        return Ok(ResolvedJdkArtifact {
            spec: *spec,
            download_url,
            expected_sha256,
            checksum_source: Some(checksum_source),
        });
    }

    Err(last_err.unwrap_or_else(|| {
        anyhow!("failed to resolve Azul package for {}", spec.cache_key())
    }))
}

fn resolve_microsoft(spec: &JdkSpec, transport: &dyn JdkTransport) -> Result<ResolvedJdkArtifact> {
    let os_ms = match spec.os {
        JdkOs::Macos => "macOS",
        JdkOs::Linux => "linux",
    };
    let arch_ms = match spec.arch {
        JdkArch::Arm64 => "aarch64",
        JdkArch::X64 => "x64",
    };
    let download_url = format!(
        "https://aka.ms/download-jdk/microsoft-jdk-{}-{}-{}.tar.gz",
        spec.version, os_ms, arch_ms
    );
    let checksum_url = format!("{download_url}.sha256sum.txt");
    let expected_sha256 = fetch_and_parse_sha256(transport, &checksum_url, spec)?;
    Ok(ResolvedJdkArtifact {
        spec: *spec,
        download_url,
        expected_sha256,
        checksum_source: Some(checksum_url),
    })
}

fn resolve_corretto(spec: &JdkSpec, transport: &dyn JdkTransport) -> Result<ResolvedJdkArtifact> {
    let arch_cor = match spec.arch {
        JdkArch::Arm64 => "aarch64",
        JdkArch::X64 => "x64",
    };
    let os_cor = match spec.os {
        JdkOs::Macos => "macos",
        JdkOs::Linux => "linux",
    };
    let artifact_name = format!(
        "amazon-corretto-{}-{}-{}-jdk.tar.gz",
        spec.version, arch_cor, os_cor
    );
    let download_url = format!("https://corretto.aws/downloads/latest/{artifact_name}");
    let checksum_url = format!("https://corretto.aws/downloads/latest_sha256/{artifact_name}");
    let expected_sha256 = fetch_and_parse_sha256(transport, &checksum_url, spec)?;
    Ok(ResolvedJdkArtifact {
        spec: *spec,
        download_url,
        expected_sha256,
        checksum_source: Some(checksum_url),
    })
}

fn resolve_openjdk(spec: &JdkSpec, transport: &dyn JdkTransport) -> Result<ResolvedJdkArtifact> {
    let version_page = format!("https://jdk.java.net/{}/", spec.version);
    let archive_page = "https://jdk.java.net/archive/";

    let mut scraped_url: Option<String> = None;
    for page_url in [version_page.as_str(), archive_page] {
        if let Ok(html) = transport.fetch_text(page_url) {
            if let Some(found) = extract_openjdk_tar_url(&html, spec) {
                scraped_url = Some(found);
                break;
            }
        }
    }

    let download_url = match scraped_url {
        Some(url) => url,
        None => pinned_openjdk_ga_url(spec).ok_or_else(|| {
            anyhow!(
                "unable to locate upstream OpenJDK {} ({}-{}) download URL from jdk.java.net",
                spec.version,
                spec.os,
                spec.arch
            )
        })?.to_string(),
    };

    let checksum_url = format!("{download_url}.sha256");
    let expected_sha256 = fetch_and_parse_sha256(transport, &checksum_url, spec)?;
    Ok(ResolvedJdkArtifact {
        spec: *spec,
        download_url,
        expected_sha256,
        checksum_source: Some(checksum_url),
    })
}

/// Extract the first matching `download.java.net/..._{os}_{arch}_bin.tar.gz` URL from `jdk.java.net` HTML.
fn extract_openjdk_tar_url(html: &str, spec: &JdkSpec) -> Option<String> {
    let os_tokens: &[&str] = match spec.os {
        JdkOs::Macos => &["macos", "osx"],
        JdkOs::Linux => &["linux"],
    };
    let arch_tokens: &[&str] = match spec.arch {
        JdkArch::Arm64 => &["aarch64", "arm64"],
        JdkArch::X64 => &["x64"],
    };
    let ver_dot = format!("openjdk-{}.", spec.version);
    let ver_underscore = format!("openjdk-{}_", spec.version);

    let mut search_from = 0usize;
    while let Some(rel_idx) = html[search_from..].find("https://download.java.net/") {
        let start = search_from + rel_idx;
        let rest = &html[start..];
        let end = rest
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>'))
            .unwrap_or(rest.len());
        let candidate = &rest[..end];
        search_from = start + end.max(1);

        if !candidate.ends_with("_bin.tar.gz") {
            continue;
        }
        let filename = candidate.rsplit('/').next().unwrap_or("");
        if !(filename.starts_with(&ver_dot) || filename.starts_with(&ver_underscore)) {
            continue;
        }

        let matches_platform = os_tokens.iter().any(|os_tok| {
            arch_tokens.iter().any(|arch_tok| {
                filename.ends_with(&format!("_{os_tok}-{arch_tok}_bin.tar.gz"))
            })
        });
        if matches_platform {
            return Some(candidate.to_string());
        }
    }
    None
}

/// Pinned fallback GA URLs for well-known `jdk.java.net` releases (`11.0.2`, `17.0.2`, `19.0.2`, `21.0.2`, `25` GA).
fn pinned_openjdk_ga_url(spec: &JdkSpec) -> Option<&'static str> {
    match (spec.version, spec.os, spec.arch) {
        (11, JdkOs::Linux, JdkArch::X64) => Some(
            "https://download.java.net/java/GA/jdk11/9/GPL/openjdk-11.0.2_linux-x64_bin.tar.gz",
        ),
        (11, JdkOs::Macos, JdkArch::X64) => Some(
            "https://download.java.net/java/GA/jdk11/9/GPL/openjdk-11.0.2_osx-x64_bin.tar.gz",
        ),
        (17, JdkOs::Linux, JdkArch::X64) => Some(
            "https://download.java.net/java/GA/jdk17.0.2/dfd4a8d0985749f896bed50d7138ee7f/8/GPL/openjdk-17.0.2_linux-x64_bin.tar.gz",
        ),
        (17, JdkOs::Linux, JdkArch::Arm64) => Some(
            "https://download.java.net/java/GA/jdk17.0.2/dfd4a8d0985749f896bed50d7138ee7f/8/GPL/openjdk-17.0.2_linux-aarch64_bin.tar.gz",
        ),
        (17, JdkOs::Macos, JdkArch::X64) => Some(
            "https://download.java.net/java/GA/jdk17.0.2/dfd4a8d0985749f896bed50d7138ee7f/8/GPL/openjdk-17.0.2_macos-x64_bin.tar.gz",
        ),
        (17, JdkOs::Macos, JdkArch::Arm64) => Some(
            "https://download.java.net/java/GA/jdk17.0.2/dfd4a8d0985749f896bed50d7138ee7f/8/GPL/openjdk-17.0.2_macos-aarch64_bin.tar.gz",
        ),
        (19, JdkOs::Linux, JdkArch::X64) => Some(
            "https://download.java.net/java/GA/jdk19.0.2/fdb695a9d9064ad6b064dc6df578380c/7/GPL/openjdk-19.0.2_linux-x64_bin.tar.gz",
        ),
        (19, JdkOs::Linux, JdkArch::Arm64) => Some(
            "https://download.java.net/java/GA/jdk19.0.2/fdb695a9d9064ad6b064dc6df578380c/7/GPL/openjdk-19.0.2_linux-aarch64_bin.tar.gz",
        ),
        (19, JdkOs::Macos, JdkArch::X64) => Some(
            "https://download.java.net/java/GA/jdk19.0.2/fdb695a9d9064ad6b064dc6df578380c/7/GPL/openjdk-19.0.2_macos-x64_bin.tar.gz",
        ),
        (19, JdkOs::Macos, JdkArch::Arm64) => Some(
            "https://download.java.net/java/GA/jdk19.0.2/fdb695a9d9064ad6b064dc6df578380c/7/GPL/openjdk-19.0.2_macos-aarch64_bin.tar.gz",
        ),
        (21, JdkOs::Linux, JdkArch::X64) => Some(
            "https://download.java.net/java/GA/jdk21.0.2/f2283984656d49d69e91c55847404208/13/GPL/openjdk-21.0.2_linux-x64_bin.tar.gz",
        ),
        (21, JdkOs::Linux, JdkArch::Arm64) => Some(
            "https://download.java.net/java/GA/jdk21.0.2/f2283984656d49d69e91c55847404208/13/GPL/openjdk-21.0.2_linux-aarch64_bin.tar.gz",
        ),
        (21, JdkOs::Macos, JdkArch::X64) => Some(
            "https://download.java.net/java/GA/jdk21.0.2/f2283984656d49d69e91c55847404208/13/GPL/openjdk-21.0.2_macos-x64_bin.tar.gz",
        ),
        (21, JdkOs::Macos, JdkArch::Arm64) => Some(
            "https://download.java.net/java/GA/jdk21.0.2/f2283984656d49d69e91c55847404208/13/GPL/openjdk-21.0.2_macos-aarch64_bin.tar.gz",
        ),
        (25, JdkOs::Linux, JdkArch::X64) => Some(
            "https://download.java.net/java/GA/jdk25/bd75d5f9689641da8e1daabeccb5528b/36/GPL/openjdk-25_linux-x64_bin.tar.gz",
        ),
        (25, JdkOs::Linux, JdkArch::Arm64) => Some(
            "https://download.java.net/java/GA/jdk25/bd75d5f9689641da8e1daabeccb5528b/36/GPL/openjdk-25_linux-aarch64_bin.tar.gz",
        ),
        (25, JdkOs::Macos, JdkArch::X64) => Some(
            "https://download.java.net/java/GA/jdk25/bd75d5f9689641da8e1daabeccb5528b/36/GPL/openjdk-25_macos-x64_bin.tar.gz",
        ),
        (25, JdkOs::Macos, JdkArch::Arm64) => Some(
            "https://download.java.net/java/GA/jdk25/bd75d5f9689641da8e1daabeccb5528b/36/GPL/openjdk-25_macos-aarch64_bin.tar.gz",
        ),
        _ => None,
    }
}

/// Default hermetic toolchains root directory.
///
/// Resolution order:
/// 1. `REWIND_TOOLCHAINS_DIR` (if non-empty)
/// 2. `$REWIND_HOME/toolchains` (if `REWIND_HOME` is non-empty)
/// 3. `~/.rewind/toolchains`
pub fn default_toolchains_root() -> PathBuf {
    resolve_toolchains_root_from_env(
        std::env::var("REWIND_TOOLCHAINS_DIR").ok().as_deref(),
        std::env::var("REWIND_HOME").ok().as_deref(),
        std::env::var("HOME").ok().as_deref(),
    )
}

fn resolve_toolchains_root_from_env(
    toolchains_dir: Option<&str>,
    rewind_home: Option<&str>,
    home: Option<&str>,
) -> PathBuf {
    if let Some(dir) = non_empty_trimmed(toolchains_dir) {
        return PathBuf::from(dir);
    }
    if let Some(rewind) = non_empty_trimmed(rewind_home) {
        return PathBuf::from(rewind).join("toolchains");
    }
    if let Some(user_home) = non_empty_trimmed(home) {
        return PathBuf::from(user_home).join(".rewind").join("toolchains");
    }
    PathBuf::from(".rewind").join("toolchains")
}

fn non_empty_trimmed(val: Option<&str>) -> Option<&str> {
    val.map(str::trim).filter(|s| !s.is_empty())
}

/// Stream-compute the lowercase hex SHA-256 digest of a file on disk.
fn sha256_file_hex(path: &Path) -> Result<String> {
    let file =
        File::open(path).with_context(|| format!("failed to open {} for SHA-256", path.display()))?;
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
    Ok(hex::encode(hasher.finalize()))
}

/// Locate `(bundle_root, relative_java_home)` inside an extracted archive staging directory.
///
/// Supports both flat layouts (`bin/java`) and macOS bundle layouts (`Contents/Home/bin/java`),
/// either directly at `staging_dir` or wrapped inside a top-level archive folder.
fn locate_extracted_jdk_bundle(staging_dir: &Path) -> Result<(PathBuf, PathBuf)> {
    if staging_dir.join("bin/java").is_file() {
        return Ok((staging_dir.to_path_buf(), PathBuf::new()));
    }
    if staging_dir.join("Contents/Home/bin/java").is_file() {
        return Ok((staging_dir.to_path_buf(), PathBuf::from("Contents/Home")));
    }

    let mut candidates: Vec<PathBuf> = WalkDir::new(staging_dir)
        .min_depth(1)
        .max_depth(2)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_dir())
        .map(|e| e.into_path())
        .collect();
    candidates.sort();

    for dir in &candidates {
        if dir.join("bin/java").is_file() {
            return Ok((dir.clone(), PathBuf::new()));
        }
    }
    for dir in &candidates {
        if dir.join("Contents/Home/bin/java").is_file() {
            return Ok((dir.clone(), PathBuf::from("Contents/Home")));
        }
    }

    bail!(
        "extracted JDK archive at {} does not contain bin/java or Contents/Home/bin/java",
        staging_dir.display()
    )
}

/// Locate `(java_home, java_exe)` inside an already installed cache root directory.
fn locate_installed_java_home(root_dir: &Path) -> Option<(PathBuf, PathBuf)> {
    let flat_exe = root_dir.join("bin/java");
    if flat_exe.is_file() {
        return Some((root_dir.to_path_buf(), flat_exe));
    }
    let mac_home = root_dir.join("Contents/Home");
    let mac_exe = mac_home.join("bin/java");
    if mac_exe.is_file() {
        return Some((mac_home, mac_exe));
    }
    None
}

/// Look up a cached and manifest-verified JDK toolchain for `spec` without network access.
pub fn cached_toolchain(
    toolchains_root: &Path,
    spec: &JdkSpec,
) -> Result<Option<CachedJdkToolchain>> {
    let cache_key = spec.cache_key();
    let root_dir = toolchains_root.join(&cache_key);
    if !root_dir.is_dir() {
        return Ok(None);
    }

    let manifest_path = root_dir.join(JDK_MANIFEST_FILENAME);
    if !manifest_path.is_file() {
        return Ok(None);
    }

    let raw = fs::read_to_string(&manifest_path)
        .with_context(|| format!("failed to read {}", manifest_path.display()))?;
    let manifest: JdkManifest = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse {}", manifest_path.display()))?;

    if manifest.vendor != spec.vendor
        || manifest.version != spec.version
        || manifest.os != spec.os
        || manifest.arch != spec.arch
    {
        bail!(
            "cached JDK manifest mismatch at {}: expected {}, found {}-{}-{}-{}",
            manifest_path.display(),
            cache_key,
            manifest.vendor,
            manifest.version,
            manifest.os,
            manifest.arch
        );
    }

    let Some((java_home, java_exe)) = locate_installed_java_home(&root_dir) else {
        return Ok(None);
    };

    Ok(Some(CachedJdkToolchain {
        spec: *spec,
        cache_key,
        root_dir,
        java_home,
        java_exe,
        manifest,
    }))
}

/// Fetch, SHA-256 verify, extract, and cache a JDK toolchain using a custom [`JdkTransport`].
///
/// Returns `cache_hit: true` without invoking `transport` if `spec` is already cached.
/// Verifies SHA-256 fail-closed before any archive extraction.
pub fn fetch_jdk_with_transport(
    toolchains_root: &Path,
    spec: &JdkSpec,
    transport: &dyn JdkTransport,
) -> Result<JdkFetchOutcome> {
    spec.validate()?;

    if let Some(toolchain) = cached_toolchain(toolchains_root, spec)? {
        return Ok(JdkFetchOutcome {
            toolchain,
            cache_hit: true,
        });
    }

    let resolved = resolve_jdk_artifact(spec, transport)?;
    if !is_sha256_hex(&resolved.expected_sha256) {
        bail!(
            "refusing to download {} without valid 64-hex SHA-256 digest (fail closed)",
            spec.cache_key()
        );
    }

    let cache_key = spec.cache_key();
    let pid = std::process::id();
    let downloads_dir = toolchains_root.join(".downloads");
    fs::create_dir_all(&downloads_dir).with_context(|| {
        format!(
            "failed to create downloads directory {}",
            downloads_dir.display()
        )
    })?;
    let temp_archive = downloads_dir.join(format!("{cache_key}-{pid}.tar.gz"));
    let _ = fs::remove_file(&temp_archive);

    if let Err(err) = transport.download_file(&resolved.download_url, &temp_archive) {
        let _ = fs::remove_file(&temp_archive);
        return Err(err);
    }

    let actual_sha256 = match sha256_file_hex(&temp_archive) {
        Ok(sum) => sum,
        Err(err) => {
            let _ = fs::remove_file(&temp_archive);
            return Err(err);
        }
    };

    if actual_sha256 != resolved.expected_sha256 {
        let _ = fs::remove_file(&temp_archive);
        return Err(anyhow::Error::new(JdkChecksumMismatch {
            vendor: spec.vendor,
            version: spec.version,
            os: spec.os,
            arch: spec.arch,
            expected_sha256: resolved.expected_sha256,
            actual_sha256,
            source_url: resolved.download_url,
        }));
    }

    let staging_dir = toolchains_root.join(format!(".staging-{cache_key}-{pid}"));
    if staging_dir.exists() {
        let _ = fs::remove_dir_all(&staging_dir);
    }
    fs::create_dir_all(&staging_dir).with_context(|| {
        format!(
            "failed to create staging directory {}",
            staging_dir.display()
        )
    })?;

    let tar_output = Command::new("tar")
        .arg("-xzf")
        .arg(&temp_archive)
        .arg("-C")
        .arg(&staging_dir)
        .output();
    let _ = fs::remove_file(&temp_archive);

    let tar_output = match tar_output {
        Ok(out) => out,
        Err(err) => {
            let _ = fs::remove_dir_all(&staging_dir);
            return Err(err).context("failed to invoke tar -xzf");
        }
    };
    if !tar_output.status.success() {
        let stderr = String::from_utf8_lossy(&tar_output.stderr);
        let _ = fs::remove_dir_all(&staging_dir);
        bail!(
            "tar -xzf failed for {} (status {:?}): {}",
            cache_key,
            tar_output.status.code(),
            stderr.trim()
        );
    }

    let (bundle_root, relative_home) = match locate_extracted_jdk_bundle(&staging_dir) {
        Ok(found) => found,
        Err(err) => {
            let _ = fs::remove_dir_all(&staging_dir);
            return Err(err);
        }
    };

    let manifest = JdkManifest {
        vendor: spec.vendor,
        version: spec.version,
        os: spec.os,
        arch: spec.arch,
        sha256: actual_sha256,
        source_url: resolved.download_url,
        fetched_at_utc: Utc::now().to_rfc3339(),
    };
    let manifest_json = serde_json::to_string_pretty(&manifest)?;
    if let Err(err) = fs::write(bundle_root.join(JDK_MANIFEST_FILENAME), manifest_json) {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(err).context("failed to write .rewind-jdk-manifest.json");
    }

    let install_dir = toolchains_root.join(&cache_key);
    if install_dir.exists() {
        let _ = fs::remove_dir_all(&install_dir);
    }
    if let Err(err) = fs::rename(&bundle_root, &install_dir) {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(err).with_context(|| {
            format!(
                "failed to move staged JDK {} into {}",
                bundle_root.display(),
                install_dir.display()
            )
        });
    }
    if bundle_root != staging_dir && staging_dir.exists() {
        let _ = fs::remove_dir_all(&staging_dir);
    }

    let java_home = if relative_home.as_os_str().is_empty() {
        install_dir.clone()
    } else {
        install_dir.join(&relative_home)
    };
    let java_exe = java_home.join("bin/java");

    Ok(JdkFetchOutcome {
        toolchain: CachedJdkToolchain {
            spec: *spec,
            cache_key,
            root_dir: install_dir,
            java_home,
            java_exe,
            manifest,
        },
        cache_hit: false,
    })
}

/// Fetch, SHA-256 verify, extract, and cache a JDK toolchain using [`CurlJdkTransport`].
pub fn fetch_jdk(toolchains_root: &Path, spec: &JdkSpec) -> Result<JdkFetchOutcome> {
    fetch_jdk_with_transport(toolchains_root, spec, &CurlJdkTransport)
}

/// List all valid cached JDK toolchains under `toolchains_root`.
pub fn list_cached_toolchains(toolchains_root: &Path) -> Result<Vec<CachedJdkToolchain>> {
    if !toolchains_root.is_dir() {
        return Ok(Vec::new());
    }

    let mut toolchains = Vec::new();
    for entry in fs::read_dir(toolchains_root).with_context(|| {
        format!(
            "failed to read toolchains directory {}",
            toolchains_root.display()
        )
    })? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let manifest_path = path.join(JDK_MANIFEST_FILENAME);
        if !manifest_path.is_file() {
            continue;
        }
        let raw = fs::read_to_string(&manifest_path)
            .with_context(|| format!("failed to read {}", manifest_path.display()))?;
        let manifest: JdkManifest = serde_json::from_str(&raw)
            .with_context(|| format!("failed to parse {}", manifest_path.display()))?;
        let spec = JdkSpec::new(manifest.vendor, manifest.version, manifest.os, manifest.arch);
        if let Some(toolchain) = cached_toolchain(toolchains_root, &spec)? {
            toolchains.push(toolchain);
        }
    }

    toolchains.sort_by(|a, b| a.cache_key.cmp(&b.cache_key));
    Ok(toolchains)
}

/// Resolve a cached JDK toolchain matching optional `vendor`/`version` and required `os`/`arch`.
///
/// When multiple candidates match, standard vendor priority (`Temurin` first) and highest
/// version take precedence.
pub fn resolve_java_executable_from_cache(
    toolchains_root: &Path,
    vendor: Option<JdkVendor>,
    version: Option<u16>,
    os: JdkOs,
    arch: JdkArch,
) -> Result<Option<CachedJdkToolchain>> {
    let mut matches: Vec<CachedJdkToolchain> = list_cached_toolchains(toolchains_root)?
        .into_iter()
        .filter(|tc| tc.spec.os == os && tc.spec.arch == arch)
        .filter(|tc| vendor.map_or(true, |v| tc.spec.vendor == v))
        .filter(|tc| version.map_or(true, |ver| tc.spec.version == ver))
        .collect();

    matches.sort_by_key(|tc| (tc.spec.vendor, Reverse(tc.spec.version)));
    Ok(matches.into_iter().next())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;
    use tempfile::tempdir;

    struct MockTransport {
        texts: HashMap<String, Result<String, String>>,
        files: HashMap<String, Vec<u8>>,
        calls: Mutex<Vec<String>>,
    }

    impl MockTransport {
        fn new() -> Self {
            Self {
                texts: HashMap::new(),
                files: HashMap::new(),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn with_text(mut self, url: impl Into<String>, body: impl Into<String>) -> Self {
            self.texts.insert(url.into(), Ok(body.into()));
            self
        }

        fn with_file(mut self, url: impl Into<String>, bytes: Vec<u8>) -> Self {
            self.files.insert(url.into(), bytes);
            self
        }

        fn call_count(&self) -> usize {
            self.calls.lock().unwrap().len()
        }
    }

    impl JdkTransport for MockTransport {
        fn fetch_text(&self, url: &str) -> Result<String> {
            self.calls.lock().unwrap().push(format!("text:{url}"));
            match self.texts.get(url) {
                Some(Ok(body)) => Ok(body.clone()),
                Some(Err(msg)) => bail!("{msg}"),
                None => bail!("mock 404 for text URL {url}"),
            }
        }

        fn download_file(&self, url: &str, dest: &Path) -> Result<()> {
            self.calls.lock().unwrap().push(format!("file:{url}"));
            let bytes = self
                .files
                .get(url)
                .ok_or_else(|| anyhow!("mock 404 for file URL {url}"))?;
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(dest, bytes)?;
            Ok(())
        }
    }

    struct FailingTransport;

    impl JdkTransport for FailingTransport {
        fn fetch_text(&self, url: &str) -> Result<String> {
            bail!("network disabled in test (fetch_text: {url})")
        }

        fn download_file(&self, url: &str, _dest: &Path) -> Result<()> {
            bail!("network disabled in test (download_file: {url})")
        }
    }

    fn create_mock_jdk_tar_gz(macos_layout: bool, nested_dir: Option<&str>) -> (Vec<u8>, String) {
        let dir = tempdir().unwrap();
        let src_root = dir.path().join("src");
        let base = match nested_dir {
            Some(sub) => src_root.join(sub),
            None => src_root.clone(),
        };
        let bin_dir = if macos_layout {
            base.join("Contents/Home/bin")
        } else {
            base.join("bin")
        };
        fs::create_dir_all(&bin_dir).unwrap();
        fs::write(bin_dir.join("java"), b"#!/bin/sh\necho mock-java\n").unwrap();

        let archive_path = dir.path().join("jdk.tar.gz");
        let status = Command::new("tar")
            .env("COPYFILE_DISABLE", "1")
            .arg("-czf")
            .arg(&archive_path)
            .arg("-C")
            .arg(&src_root)
            .arg(".")
            .status()
            .unwrap();
        assert!(status.success(), "tar -czf failed in test helper");
        let bytes = fs::read(&archive_path).unwrap();
        let sha = sha256_file_hex(&archive_path).unwrap();
        (bytes, sha)
    }

    #[test]
    fn vendor_and_platform_parsing_and_metadata() {
        assert_eq!(JdkVendor::all().len(), 6);
        for v in JdkVendor::all() {
            assert_eq!(v.license_note(), "GPLv2+CE");
            assert_eq!(JdkVendor::from_str_name(v.as_str()), Some(*v));
            assert_eq!(v.to_string(), v.as_str());
        }
        assert_eq!(JdkVendor::from_str_name("ZULU-CRAC"), Some(JdkVendor::ZuluCrac));
        assert_eq!(JdkVendor::from_str_name("unknown"), None);

        assert_eq!(JdkOs::from_str_name("darwin"), Some(JdkOs::Macos));
        assert_eq!(JdkOs::from_str_name("macos"), Some(JdkOs::Macos));
        assert_eq!(JdkOs::from_str_name("linux"), Some(JdkOs::Linux));

        assert_eq!(JdkArch::from_str_name("aarch64"), Some(JdkArch::Arm64));
        assert_eq!(JdkArch::from_str_name("arm64"), Some(JdkArch::Arm64));
        assert_eq!(JdkArch::from_str_name("x86_64"), Some(JdkArch::X64));
        assert_eq!(JdkArch::from_str_name("amd64"), Some(JdkArch::X64));
        assert_eq!(JdkArch::from_str_name("x64"), Some(JdkArch::X64));

        assert!(validate_jdk_version(21).is_ok());
        assert!(validate_jdk_version(17).is_ok());
        assert!(validate_jdk_version(16).is_err());
    }

    #[test]
    fn matrix_validation_enforces_vendor_os_arch_version_rules() {
        let all_os = [JdkOs::Macos, JdkOs::Linux];
        let all_arch = [JdkArch::Arm64, JdkArch::X64];

        for &ver in SUPPORTED_JDK_VERSIONS {
            for os in all_os {
                for arch in all_arch {
                    // Temurin: everything except JDK 8 on macos-arm64
                    let temurin = JdkSpec::new(JdkVendor::Temurin, ver, os, arch);
                    if ver == 8 && os == JdkOs::Macos && arch == JdkArch::Arm64 {
                        let err = temurin.validate().unwrap_err().to_string();
                        assert!(err.contains("zulu"), "expected zulu suggestion: {err}");
                        assert!(err.contains("x64"), "expected x64 suggestion: {err}");
                    } else {
                        assert!(temurin.validate().is_ok(), "unexpected err for {temurin:?}");
                    }

                    // Zulu: all supported
                    let zulu = JdkSpec::new(JdkVendor::Zulu, ver, os, arch);
                    assert!(zulu.validate().is_ok(), "unexpected err for {zulu:?}");

                    // ZuluCrac: 17, 21, 25 on Linux only
                    let crac = JdkSpec::new(JdkVendor::ZuluCrac, ver, os, arch);
                    if os == JdkOs::Linux && matches!(ver, 17 | 21 | 25) {
                        assert!(crac.validate().is_ok(), "unexpected err for {crac:?}");
                    } else {
                        let err = crac.validate().unwrap_err().to_string();
                        assert!(err.contains("CRIU") || err.contains("Linux"), "{err}");
                        assert!(err.contains("--os linux"), "{err}");
                        assert!(err.contains("--vendor zulu"), "{err}");
                    }

                    // Microsoft: 11, 17, 21, 25
                    let ms = JdkSpec::new(JdkVendor::Microsoft, ver, os, arch);
                    if matches!(ver, 11 | 17 | 21 | 25) {
                        assert!(ms.validate().is_ok(), "unexpected err for {ms:?}");
                    } else {
                        assert!(ms.validate().is_err(), "expected err for {ms:?}");
                    }

                    // Corretto: 8 (except macos-arm64), 11, 17, 21, 25
                    let cor = JdkSpec::new(JdkVendor::Corretto, ver, os, arch);
                    if ver == 19 || (ver == 8 && os == JdkOs::Macos && arch == JdkArch::Arm64) {
                        assert!(cor.validate().is_err(), "expected err for {cor:?}");
                    } else {
                        assert!(cor.validate().is_ok(), "unexpected err for {cor:?}");
                    }

                    // OpenJDK: 11 (x64 only), 17, 19, 21, 25
                    let ojdk = JdkSpec::new(JdkVendor::Openjdk, ver, os, arch);
                    if ver == 8 || (ver == 11 && arch == JdkArch::Arm64) {
                        assert!(ojdk.validate().is_err(), "expected err for {ojdk:?}");
                    } else {
                        assert!(ojdk.validate().is_ok(), "unexpected err for {ojdk:?}");
                    }
                }
            }
        }

        let dir = tempdir().unwrap();
        let catalog = matrix_catalog(dir.path());
        assert_eq!(catalog.len(), 6 * 6 * 2 * 2);
        assert!(catalog.iter().all(|e| !e.cached));
    }

    #[test]
    fn fetch_verifies_and_extracts_all_six_vendors_and_both_layouts() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        // 1. Temurin (macOS Contents/Home layout via inline checksum)
        let (bytes, sha) = create_mock_jdk_tar_gz(true, Some("jdk-21.0.2+13"));
        let temurin_url = "https://github.com/adoptium/temurin21-binaries/releases/download/jdk-21.0.2/OpenJDK21U-jdk_aarch64_mac_hotspot_21.0.2.tar.gz";
        let temurin_api = "https://api.adoptium.net/v3/assets/feature_releases/21/ga?os=mac&architecture=aarch64&image_type=jdk&jvm_impl=hotspot&heap_size=normal&vendor=eclipse&page_size=1";
        let temurin_json = format!(
            r#"[{{"binaries":[{{"package":{{"link":"{temurin_url}","checksum":"{sha}"}}}}]}}]"#
        );
        let transport = MockTransport::new()
            .with_text(temurin_api, temurin_json)
            .with_file(temurin_url, bytes);
        let spec_temurin = JdkSpec::new(JdkVendor::Temurin, 21, JdkOs::Macos, JdkArch::Arm64);
        let temurin_out = fetch_jdk_with_transport(root, &spec_temurin, &transport).unwrap();
        assert!(!temurin_out.cache_hit);
        assert!(temurin_out.toolchain.java_exe.ends_with("Contents/Home/bin/java"));
        assert!(temurin_out.toolchain.java_exe.is_file());
        assert!(temurin_out
            .toolchain
            .root_dir
            .join(JDK_MANIFEST_FILENAME)
            .is_file());

        // 2. Zulu (flat layout)
        let (bytes, sha) = create_mock_jdk_tar_gz(false, None);
        let zulu_api = "https://api.azul.com/metadata/v1/zulu/packages/?java_version=17&os=macos&arch=aarch64&java_package_type=jdk&archive_type=tar.gz&release_status=ga&availability_types=CA&latest=true";
        let zulu_url = "https://cdn.azul.com/zulu/bin/zulu17.48.15-ca-jdk17.0.10-macosx_aarch64.tar.gz";
        let zulu_json = format!(r#"[{{"download_url":"{zulu_url}","sha256_hash":"{sha}"}}]"#);
        let transport = MockTransport::new()
            .with_text(zulu_api, zulu_json)
            .with_file(zulu_url, bytes);
        let spec_zulu = JdkSpec::new(JdkVendor::Zulu, 17, JdkOs::Macos, JdkArch::Arm64);
        let out = fetch_jdk_with_transport(root, &spec_zulu, &transport).unwrap();
        assert!(!out.cache_hit);
        assert!(out.toolchain.java_exe.ends_with("bin/java"));
        assert!(!out.toolchain.java_exe.to_string_lossy().contains("Contents/Home"));

        // 3. ZuluCrac (crac_supported=true, skips musl, fetches sha256_hash via package_uuid)
        let (bytes, sha) = create_mock_jdk_tar_gz(false, Some("zulu21-crac"));
        let crac_api = "https://api.azul.com/metadata/v1/zulu/packages/?java_version=21&os=linux&arch=amd64&java_package_type=jdk&crac_supported=true&archive_type=tar.gz&release_status=ga&availability_types=CA&latest=true";
        let crac_detail = "https://api.azul.com/metadata/v1/zulu/packages/uuid-glibc-1";
        let crac_url = "https://cdn.azul.com/zulu/bin/zulu21-crac-linux_x64.tar.gz";
        let crac_list_json = format!(
            r#"[{{"name":"zulu21-crac-linux_musl_x64.tar.gz","download_url":"https://cdn.azul.com/zulu/bin/musl.tar.gz","package_uuid":"uuid-musl"}},{{"name":"zulu21-crac-linux_x64.tar.gz","download_url":"{crac_url}","package_uuid":"uuid-glibc-1"}}]"#
        );
        let crac_detail_json = format!(r#"{{"download_url":"{crac_url}","sha256_hash":"{sha}"}}"#);
        let transport = MockTransport::new()
            .with_text(crac_api, crac_list_json)
            .with_text(crac_detail, crac_detail_json)
            .with_file(crac_url, bytes);
        let spec_crac = JdkSpec::new(JdkVendor::ZuluCrac, 21, JdkOs::Linux, JdkArch::X64);
        let out = fetch_jdk_with_transport(root, &spec_crac, &transport).unwrap();
        assert!(out.toolchain.java_exe.is_file());

        // 4. Microsoft
        let (bytes, sha) = create_mock_jdk_tar_gz(false, Some("jdk-21.0.2"));
        let ms_url = "https://aka.ms/download-jdk/microsoft-jdk-21-linux-x64.tar.gz";
        let ms_sum_url = format!("{ms_url}.sha256sum.txt");
        let transport = MockTransport::new()
            .with_text(ms_sum_url, format!("{sha}  microsoft-jdk-21-linux-x64.tar.gz\n"))
            .with_file(ms_url, bytes);
        let spec_ms = JdkSpec::new(JdkVendor::Microsoft, 21, JdkOs::Linux, JdkArch::X64);
        let out = fetch_jdk_with_transport(root, &spec_ms, &transport).unwrap();
        assert!(out.toolchain.java_exe.is_file());

        // 5. Corretto
        let (bytes, sha) = create_mock_jdk_tar_gz(true, Some("amazon-corretto-21.jdk"));
        let cor_url = "https://corretto.aws/downloads/latest/amazon-corretto-21-aarch64-macos-jdk.tar.gz";
        let cor_sum_url = "https://corretto.aws/downloads/latest_sha256/amazon-corretto-21-aarch64-macos-jdk.tar.gz";
        let transport = MockTransport::new()
            .with_text(cor_sum_url, sha)
            .with_file(cor_url, bytes);
        let spec_cor = JdkSpec::new(JdkVendor::Corretto, 21, JdkOs::Macos, JdkArch::Arm64);
        let out = fetch_jdk_with_transport(root, &spec_cor, &transport).unwrap();
        assert!(out.toolchain.java_exe.ends_with("Contents/Home/bin/java"));

        // 6. OpenJDK (parsed from jdk.java.net/archive/ HTML)
        let (bytes, sha) = create_mock_jdk_tar_gz(false, Some("jdk-21.0.2"));
        let ojdk_url = "https://download.java.net/java/GA/jdk21.0.2/f2283984656d49d69e91c55847404208/13/GPL/openjdk-21.0.2_linux-aarch64_bin.tar.gz";
        let ojdk_sha_url = format!("{ojdk_url}.sha256");
        let archive_html = format!(
            r#"<html><body><a href="{ojdk_url}">tar.gz</a> <a href="{ojdk_sha_url}">sha256</a></body></html>"#
        );
        let transport = MockTransport::new()
            .with_text("https://jdk.java.net/archive/", archive_html)
            .with_text(ojdk_sha_url, format!("{sha}\n"))
            .with_file(ojdk_url, bytes);
        let spec_ojdk = JdkSpec::new(JdkVendor::Openjdk, 21, JdkOs::Linux, JdkArch::Arm64);
        let out = fetch_jdk_with_transport(root, &spec_ojdk, &transport).unwrap();
        assert!(out.toolchain.java_exe.is_file());

        // Offline cache hit on second call with FailingTransport
        let cached_out = fetch_jdk_with_transport(root, &spec_temurin, &FailingTransport).unwrap();
        assert!(cached_out.cache_hit);
        assert_eq!(cached_out.toolchain.java_exe, temurin_out.toolchain.java_exe);
        assert!(cached_out.toolchain.java_exe.is_file());

        // Discovery APIs
        let all_cached = list_cached_toolchains(root).unwrap();
        assert_eq!(all_cached.len(), 6);

        // matrix_catalog reflects cached = true for installed entries
        let catalog = matrix_catalog(root);
        let temurin_entry = catalog
            .iter()
            .find(|e| e.cache_key == spec_temurin.cache_key())
            .unwrap();
        assert!(temurin_entry.supported);
        assert!(temurin_entry.cached);

        // Standard discovery on macos-arm64 prefers Temurin over Zulu/Corretto
        let resolved_mac = resolve_java_executable_from_cache(
            root,
            None,
            None,
            JdkOs::Macos,
            JdkArch::Arm64,
        )
        .unwrap()
        .unwrap();
        assert_eq!(resolved_mac.spec.vendor, JdkVendor::Temurin);

        // Explicit vendor filter works
        let resolved_crac = resolve_java_executable_from_cache(
            root,
            Some(JdkVendor::ZuluCrac),
            Some(21),
            JdkOs::Linux,
            JdkArch::X64,
        )
        .unwrap()
        .unwrap();
        assert_eq!(resolved_crac.spec, spec_crac);
    }

    #[test]
    fn fail_closed_on_sha256_mismatch_deletes_temp_and_skips_extract() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        let (bytes, actual_sha) = create_mock_jdk_tar_gz(false, None);
        let wrong_sha = "0".repeat(64);
        assert_ne!(actual_sha, wrong_sha);

        let ms_url = "https://aka.ms/download-jdk/microsoft-jdk-21-linux-x64.tar.gz";
        let ms_sum_url = format!("{ms_url}.sha256sum.txt");
        let transport = MockTransport::new()
            .with_text(ms_sum_url, format!("{wrong_sha}  microsoft-jdk-21-linux-x64.tar.gz\n"))
            .with_file(ms_url, bytes);

        let spec = JdkSpec::new(JdkVendor::Microsoft, 21, JdkOs::Linux, JdkArch::X64);
        let err = fetch_jdk_with_transport(root, &spec, &transport).unwrap_err();
        let mismatch = err
            .downcast_ref::<JdkChecksumMismatch>()
            .expect("error should downcast to JdkChecksumMismatch");
        assert_eq!(mismatch.expected_sha256, wrong_sha);
        assert_eq!(mismatch.actual_sha256, actual_sha);
        assert_eq!(mismatch.source_url, ms_url);

        // Cache directory must not exist
        assert!(!root.join(spec.cache_key()).exists());

        // Temporary download file must have been removed
        let downloads_dir = root.join(".downloads");
        if downloads_dir.is_dir() {
            let remaining: Vec<_> = fs::read_dir(&downloads_dir).unwrap().collect();
            assert!(
                remaining.is_empty(),
                "expected .downloads to be empty after mismatch"
            );
        }
    }

    #[test]
    fn fail_closed_on_missing_or_invalid_checksum() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        let (bytes, _) = create_mock_jdk_tar_gz(false, None);
        let temurin_url = "https://example.invalid/temurin.tar.gz";
        let temurin_api = "https://api.adoptium.net/v3/assets/feature_releases/21/ga?os=linux&architecture=x64&image_type=jdk&jvm_impl=hotspot&heap_size=normal&vendor=eclipse&page_size=1";
        // Neither checksum nor checksum_link present
        let temurin_json = format!(r#"[{{"binaries":[{{"package":{{"link":"{temurin_url}"}}}}]}}]"#);
        let transport = MockTransport::new()
            .with_text(temurin_api, temurin_json)
            .with_file(temurin_url, bytes);

        let spec = JdkSpec::new(JdkVendor::Temurin, 21, JdkOs::Linux, JdkArch::X64);
        let err = fetch_jdk_with_transport(root, &spec, &transport).unwrap_err();
        assert!(err.to_string().contains("checksum"), "{err}");
        // download_file must never be invoked when checksum metadata is missing
        assert_eq!(transport.call_count(), 1);
        assert!(!root.join(spec.cache_key()).exists());

        assert!(parse_sha256_digest("").is_err());
        assert!(parse_sha256_digest("not-a-sha256").is_err());
        assert!(parse_sha256_digest(&"a".repeat(63)).is_err());
    }

    #[test]
    fn temurin_checksum_link_and_openjdk_pinned_fallback_and_cache_priority() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        // Temurin resolving via checksum_link when inline checksum is omitted
        let (bytes, sha) = create_mock_jdk_tar_gz(false, Some("jdk-17.0.10+7"));
        let temurin_url = "https://github.com/adoptium/temurin17-binaries/releases/download/jdk-17.0.10/OpenJDK17U-jdk_x64_linux_hotspot_17.0.10.tar.gz";
        let temurin_sum_url = format!("{temurin_url}.sha256.txt");
        let temurin_api = "https://api.adoptium.net/v3/assets/feature_releases/17/ga?os=linux&architecture=x64&image_type=jdk&jvm_impl=hotspot&heap_size=normal&vendor=eclipse&page_size=1";
        let temurin_json = format!(
            r#"[{{"binaries":[{{"package":{{"link":"{temurin_url}","checksum_link":"{temurin_sum_url}"}}}}]}}]"#
        );
        let transport = MockTransport::new()
            .with_text(temurin_api, temurin_json)
            .with_text(&temurin_sum_url, format!("{sha}  OpenJDK17U.tar.gz\n"))
            .with_file(temurin_url, bytes);
        let spec_t17 = JdkSpec::new(JdkVendor::Temurin, 17, JdkOs::Linux, JdkArch::X64);
        fetch_jdk_with_transport(root, &spec_t17, &transport).unwrap();

        // Also cache Temurin 21 on linux-x64 to verify highest version wins when version is None
        let (bytes21, sha21) = create_mock_jdk_tar_gz(false, Some("jdk-21.0.2+13"));
        let t21_url = "https://github.com/adoptium/temurin21-binaries/releases/download/jdk-21.0.2/OpenJDK21U-jdk_x64_linux_hotspot_21.0.2.tar.gz";
        let t21_api = "https://api.adoptium.net/v3/assets/feature_releases/21/ga?os=linux&architecture=x64&image_type=jdk&jvm_impl=hotspot&heap_size=normal&vendor=eclipse&page_size=1";
        let t21_json = format!(
            r#"[{{"binaries":[{{"package":{{"link":"{t21_url}","checksum":"{sha21}"}}}}]}}]"#
        );
        let transport21 = MockTransport::new()
            .with_text(t21_api, t21_json)
            .with_file(t21_url, bytes21);
        let spec_t21 = JdkSpec::new(JdkVendor::Temurin, 21, JdkOs::Linux, JdkArch::X64);
        fetch_jdk_with_transport(root, &spec_t21, &transport21).unwrap();

        let best = resolve_java_executable_from_cache(
            root,
            None,
            None,
            JdkOs::Linux,
            JdkArch::X64,
        )
        .unwrap()
        .unwrap();
        assert_eq!(best.spec, spec_t21);

        let missing = resolve_java_executable_from_cache(
            root,
            Some(JdkVendor::Corretto),
            Some(25),
            JdkOs::Linux,
            JdkArch::X64,
        )
        .unwrap();
        assert!(missing.is_none());

        // OpenJDK pinned fallback when HTML pages yield no matching link
        let (bytes_ojdk, sha_ojdk) = create_mock_jdk_tar_gz(false, Some("jdk-25"));
        let pinned_url = "https://download.java.net/java/GA/jdk25/bd75d5f9689641da8e1daabeccb5528b/36/GPL/openjdk-25_linux-x64_bin.tar.gz";
        let pinned_sha_url = format!("{pinned_url}.sha256");
        let transport_ojdk = MockTransport::new()
            .with_text("https://jdk.java.net/25/", "<html><body>no links</body></html>")
            .with_text("https://jdk.java.net/archive/", "<html><body>empty</body></html>")
            .with_text(&pinned_sha_url, sha_ojdk)
            .with_file(pinned_url, bytes_ojdk);
        let spec_ojdk25 = JdkSpec::new(JdkVendor::Openjdk, 25, JdkOs::Linux, JdkArch::X64);
        let ojdk_out = fetch_jdk_with_transport(root, &spec_ojdk25, &transport_ojdk).unwrap();
        assert_eq!(ojdk_out.toolchain.manifest.source_url, pinned_url);

        // default_toolchains_root env precedence
        assert_eq!(
            resolve_toolchains_root_from_env(Some("/custom/jdk"), Some("/rw"), Some("/home/u")),
            PathBuf::from("/custom/jdk")
        );
        assert_eq!(
            resolve_toolchains_root_from_env(Some("  "), Some("/rw"), Some("/home/u")),
            PathBuf::from("/rw/toolchains")
        );
        assert_eq!(
            resolve_toolchains_root_from_env(None, Some(""), Some("/home/u")),
            PathBuf::from("/home/u/.rewind/toolchains")
        );
    }
}
