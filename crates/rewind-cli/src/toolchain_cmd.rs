//! Hermetic GPLv2+CE JDK toolchain fetch and catalog (`rewind jdk-fetch`) CLI handler.

use crate::pointers::{attach_next_json, print_next_pointers};
use anyhow::{anyhow, Result};
use clap::{Args, ValueEnum};
use rewind_cli_common::commands::{flush_ignoring_broken_pipe, write_line_ignoring_broken_pipe};
use rewind_core::jdk_toolchain::{
    default_toolchains_root, fetch_jdk_with_transport, list_cached_toolchains, matrix_catalog,
    CachedJdkToolchain, CurlJdkTransport, JdkArch, JdkMatrixEntry, JdkOs, JdkSpec, JdkTransport,
    JdkVendor,
};
pub use rewindjvm_cli::CliJdkVendor;
use serde::Serialize;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Target operating system choices accepted on `rewind jdk-fetch --os`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum CliJdkOs {
    Macos,
    Linux,
}

impl From<CliJdkOs> for JdkOs {
    fn from(value: CliJdkOs) -> Self {
        match value {
            CliJdkOs::Macos => JdkOs::Macos,
            CliJdkOs::Linux => JdkOs::Linux,
        }
    }
}

/// Target CPU architecture choices accepted on `rewind jdk-fetch --arch`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum CliJdkArch {
    Arm64,
    X64,
}

impl From<CliJdkArch> for JdkArch {
    fn from(value: CliJdkArch) -> Self {
        match value {
            CliJdkArch::Arm64 => JdkArch::Arm64,
            CliJdkArch::X64 => JdkArch::X64,
        }
    }
}

/// CLI arguments for `rewind jdk-fetch`.
#[derive(Clone, Debug, Args)]
pub struct JdkFetchArgs {
    /// JDK major version (`8`, `11`, `17`, `19`, `21`, `25`).
    #[arg(long, value_name = "VER", required_unless_present = "list")]
    pub version: Option<u16>,

    /// Hermetic GPLv2+CE OpenJDK vendor.
    #[arg(long, value_enum, default_value_t = CliJdkVendor::Temurin)]
    pub vendor: CliJdkVendor,

    /// Target operating system (`macos`, `linux`; defaults to host OS).
    #[arg(long, value_enum)]
    pub os: Option<CliJdkOs>,

    /// Target CPU architecture (`arm64`, `x64`; defaults to host architecture).
    #[arg(long, value_enum)]
    pub arch: Option<CliJdkArch>,

    /// List cached toolchains and the supported multi-vendor compatibility matrix.
    #[arg(long)]
    pub list: bool,

    /// Emit machine-readable JSON including `"next"` command pointers.
    #[arg(long)]
    pub json: bool,
}

/// Structured result emitted by `rewind jdk-fetch`.
#[derive(Serialize, Clone, Debug, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct JdkFetchCliReport {
    pub mode: String,
    pub toolchains_root: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vendor: Option<JdkVendor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os: Option<JdkOs>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arch: Option<JdkArch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub java_home: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub java_exe: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_hit: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_toolchains: Option<Vec<CachedJdkToolchain>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matrix: Option<Vec<JdkMatrixEntry>>,
    #[serde(skip)]
    pub next: Vec<String>,
}

fn build_fetch_next_pointers(spec: &JdkSpec) -> Vec<String> {
    vec![
        format!(
            "rewind check --jdk-vendor {} --jdk-version {} -- <TARGET>",
            spec.vendor, spec.version
        ),
        "rewind snapshot-doctor".to_string(),
    ]
}

fn build_list_next_pointers(cached: &[CachedJdkToolchain]) -> Vec<String> {
    let first = if let Some(tc) = cached.first() {
        format!(
            "rewind check --jdk-vendor {} --jdk-version {} -- <TARGET>",
            tc.spec.vendor, tc.spec.version
        )
    } else {
        "rewind jdk-fetch --vendor temurin --version 21".to_string()
    };
    vec![first, "rewind snapshot-doctor".to_string()]
}

/// Execute `rewind jdk-fetch` against an explicit `toolchains_root` and [`JdkTransport`].
pub fn execute_jdk_fetch_with_transport(
    args: &JdkFetchArgs,
    toolchains_root: &Path,
    transport: &dyn JdkTransport,
) -> Result<JdkFetchCliReport> {
    if args.list {
        let cached = list_cached_toolchains(toolchains_root)?;
        let matrix = matrix_catalog(toolchains_root);
        let next = build_list_next_pointers(&cached);
        return Ok(JdkFetchCliReport {
            mode: "list".to_string(),
            toolchains_root: toolchains_root.to_path_buf(),
            vendor: None,
            version: None,
            os: None,
            arch: None,
            cache_key: None,
            java_home: None,
            java_exe: None,
            sha256: None,
            source_url: None,
            cache_hit: None,
            license: None,
            cached_toolchains: Some(cached),
            matrix: Some(matrix),
            next,
        });
    }

    let version = args
        .version
        .ok_or_else(|| anyhow!("--version <VER> is required unless --list is passed"))?;
    let vendor: JdkVendor = args.vendor.into();
    let os = args.os.map(Into::into).unwrap_or_else(JdkOs::host_default);
    let arch = args
        .arch
        .map(Into::into)
        .unwrap_or_else(JdkArch::host_default);

    let spec = JdkSpec::new(vendor, version, os, arch);
    spec.validate()?;

    let outcome = fetch_jdk_with_transport(toolchains_root, &spec, transport)?;
    let next = build_fetch_next_pointers(&spec);

    Ok(JdkFetchCliReport {
        mode: "fetch".to_string(),
        toolchains_root: toolchains_root.to_path_buf(),
        vendor: Some(spec.vendor),
        version: Some(spec.version),
        os: Some(spec.os),
        arch: Some(spec.arch),
        cache_key: Some(outcome.toolchain.cache_key),
        java_home: Some(outcome.toolchain.java_home),
        java_exe: Some(outcome.toolchain.java_exe),
        sha256: Some(outcome.toolchain.manifest.sha256),
        source_url: Some(outcome.toolchain.manifest.source_url),
        cache_hit: Some(outcome.cache_hit),
        license: Some(spec.vendor.license_note().to_string()),
        cached_toolchains: None,
        matrix: None,
        next,
    })
}

/// Format and write a [`JdkFetchCliReport`] in human-readable or `--json` mode.
pub fn emit_jdk_fetch_output(
    report: &JdkFetchCliReport,
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json_mode {
        let val = attach_next_json(serde_json::to_value(report)?, report.next.clone());
        write_line_ignoring_broken_pipe(
            out,
            format_args!("{}", serde_json::to_string_pretty(&val)?),
        )?;
        return flush_ignoring_broken_pipe(out);
    }

    if report.mode == "list" {
        let mut keep = write_line_ignoring_broken_pipe(
            out,
            format_args!("toolchainsRoot: {}", report.toolchains_root.display()),
        )?;

        let cached = report.cached_toolchains.as_deref().unwrap_or(&[]);
        if keep {
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!("cached toolchains ({}):", cached.len()),
            )?;
        }
        if keep && cached.is_empty() {
            keep = write_line_ignoring_broken_pipe(out, format_args!("  (none)"))?;
        } else {
            for tc in cached {
                if !keep {
                    break;
                }
                keep = write_line_ignoring_broken_pipe(
                    out,
                    format_args!(
                        "  {}  javaHome={}  javaExe={}  sha256={}  license={}",
                        tc.cache_key,
                        tc.java_home.display(),
                        tc.java_exe.display(),
                        tc.manifest.sha256,
                        tc.spec.vendor.license_note()
                    ),
                )?;
            }
        }

        let matrix = report.matrix.as_deref().unwrap_or(&[]);
        let supported_entries: Vec<&JdkMatrixEntry> =
            matrix.iter().filter(|e| e.supported).collect();
        if keep {
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "supported matrix ({} supported / {} total):",
                    supported_entries.len(),
                    matrix.len()
                ),
            )?;
        }
        for entry in supported_entries {
            if !keep {
                break;
            }
            let status = if entry.cached { "cached" } else { "avail " };
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!("  [{status}] {}  {}", entry.cache_key, entry.note),
            )?;
        }

        if keep {
            print_next_pointers(out, &report.next)?;
        }
        return flush_ignoring_broken_pipe(out);
    }

    let cache_key = report.cache_key.as_deref().unwrap_or("unknown");
    let cache_hit = report.cache_hit.unwrap_or(false);
    let license = report.license.as_deref().unwrap_or("GPLv2+CE");
    let mut keep = write_line_ignoring_broken_pipe(
        out,
        format_args!("jdk-fetch: {cache_key} (cacheHit={cache_hit}, license={license})"),
    )?;
    if keep {
        if let Some(ref home) = report.java_home {
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!("javaHome: {}", home.display()),
            )?;
        }
    }
    if keep {
        if let Some(ref exe) = report.java_exe {
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!("javaExe: {}", exe.display()),
            )?;
        }
    }
    if keep {
        if let Some(ref sha) = report.sha256 {
            keep = write_line_ignoring_broken_pipe(out, format_args!("sha256: {sha}"))?;
        }
    }
    if keep {
        if let Some(ref url) = report.source_url {
            keep = write_line_ignoring_broken_pipe(out, format_args!("sourceUrl: {url}"))?;
        }
    }
    if keep {
        print_next_pointers(out, &report.next)?;
    }
    flush_ignoring_broken_pipe(out)
}

/// CLI handler for `rewind jdk-fetch`.
pub fn handle_jdk_fetch(args: &JdkFetchArgs) -> Result<i32> {
    let toolchains_root = default_toolchains_root();
    let transport = CurlJdkTransport;
    let report = execute_jdk_fetch_with_transport(args, &toolchains_root, &transport)?;
    let stdout = io::stdout();
    let mut out = stdout.lock();
    emit_jdk_fetch_output(&report, args.json, &mut out)?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::bail;
    use clap::Parser;
    use serde_json::Value;
    use std::collections::HashMap;
    use std::fs;
    use std::process::Command;
    use std::sync::Mutex;
    use tempfile::tempdir;

    #[derive(Debug, Parser)]
    struct TestCli {
        #[command(flatten)]
        args: JdkFetchArgs,
    }

    struct MockTransport {
        texts: HashMap<String, String>,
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
            self.texts.insert(url.into(), body.into());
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
            self.texts
                .get(url)
                .cloned()
                .ok_or_else(|| anyhow!("mock 404 for text URL {url}"))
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

    fn create_mock_jdk_tar_gz(macos_layout: bool) -> (Vec<u8>, String) {
        let dir = tempdir().unwrap();
        let src_root = dir.path().join("jdk-21");
        let bin_dir = if macos_layout {
            src_root.join("Contents/Home/bin")
        } else {
            src_root.join("bin")
        };
        fs::create_dir_all(&bin_dir).unwrap();
        fs::write(bin_dir.join("java"), b"#!/bin/sh\necho mock-java\n").unwrap();

        let archive_path = dir.path().join("jdk.tar.gz");
        let status = Command::new("tar")
            .env("COPYFILE_DISABLE", "1")
            .arg("-czf")
            .arg(&archive_path)
            .arg("-C")
            .arg(dir.path())
            .arg("jdk-21")
            .status()
            .unwrap();
        assert!(status.success(), "tar -czf failed in test");
        let bytes = fs::read(&archive_path).unwrap();
        let sha = rewind_core::hash::sha256_hex(&bytes);
        (bytes, sha)
    }

    #[test]
    fn jdk_fetch_args_require_version_unless_list_and_parse_all_flags() {
        let missing_ver = TestCli::try_parse_from(["jdk-fetch"]);
        assert!(missing_ver.is_err(), "--version must be required without --list");

        let list_cli = TestCli::try_parse_from(["jdk-fetch", "--list", "--json"]).unwrap();
        assert!(list_cli.args.list);
        assert!(list_cli.args.json);
        assert_eq!(list_cli.args.version, None);
        assert_eq!(list_cli.args.vendor, CliJdkVendor::Temurin);

        let fetch_cli = TestCli::try_parse_from([
            "jdk-fetch",
            "--version",
            "21",
            "--vendor",
            "zulu-crac",
            "--os",
            "linux",
            "--arch",
            "x64",
            "--json",
        ])
        .unwrap();
        assert_eq!(fetch_cli.args.version, Some(21));
        assert_eq!(fetch_cli.args.vendor, CliJdkVendor::ZuluCrac);
        assert_eq!(fetch_cli.args.os, Some(CliJdkOs::Linux));
        assert_eq!(fetch_cli.args.arch, Some(CliJdkArch::X64));
        assert!(!fetch_cli.args.list);
        assert!(fetch_cli.args.json);
    }

    #[test]
    fn cli_os_and_arch_convert_to_core_types() {
        assert_eq!(JdkOs::from(CliJdkOs::Macos), JdkOs::Macos);
        assert_eq!(JdkOs::from(CliJdkOs::Linux), JdkOs::Linux);
        assert_eq!(JdkArch::from(CliJdkArch::Arm64), JdkArch::Arm64);
        assert_eq!(JdkArch::from(CliJdkArch::X64), JdkArch::X64);
    }

    #[test]
    fn execute_jdk_fetch_validates_fetches_caches_and_emits_outputs() {
        let root = tempdir().unwrap();
        let (bytes, sha) = create_mock_jdk_tar_gz(false);
        let api_url = "https://api.adoptium.net/v3/assets/feature_releases/21/ga?os=linux&architecture=x64&image_type=jdk&jvm_impl=hotspot&heap_size=normal&vendor=eclipse&page_size=1";
        let dl_url = "https://example.invalid/temurin-21-linux-x64.tar.gz";
        let api_json = format!(
            r#"[{{"binaries":[{{"package":{{"link":"{dl_url}","checksum":"{sha}"}}}}]}}]"#
        );
        let transport = MockTransport::new()
            .with_text(api_url, api_json)
            .with_file(dl_url, bytes);

        let args = JdkFetchArgs {
            version: Some(21),
            vendor: CliJdkVendor::Temurin,
            os: Some(CliJdkOs::Linux),
            arch: Some(CliJdkArch::X64),
            list: false,
            json: true,
        };

        let first = execute_jdk_fetch_with_transport(&args, root.path(), &transport).unwrap();
        assert_eq!(first.mode, "fetch");
        assert_eq!(first.cache_hit, Some(false));
        assert_eq!(first.license.as_deref(), Some("GPLv2+CE"));
        assert_eq!(first.sha256.as_deref(), Some(sha.as_str()));
        assert_eq!(first.cache_key.as_deref(), Some("temurin-21-linux-x64"));
        assert!(first.java_exe.as_ref().unwrap().is_file());
        assert_eq!(transport.call_count(), 2);
        assert!(first
            .next
            .iter()
            .any(|n| n.contains("rewind check --jdk-vendor temurin --jdk-version 21")));
        assert!(first.next.iter().any(|n| n == "rewind snapshot-doctor"));

        // Verify JSON serialization attaches "next" array and expected camelCase keys.
        let mut json_buf = Vec::new();
        emit_jdk_fetch_output(&first, true, &mut json_buf).unwrap();
        let json_val: Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(json_val["cacheHit"], Value::Bool(false));
        assert_eq!(json_val["license"], Value::String("GPLv2+CE".to_string()));
        assert_eq!(json_val["sha256"], Value::String(sha.clone()));
        assert!(json_val["javaHome"].as_str().is_some());
        assert!(json_val["javaExe"].as_str().is_some());
        let next_arr = json_val["next"].as_array().unwrap();
        assert_eq!(next_arr.len(), 2);

        // Verify human-readable output prints key fields and next: lines.
        let mut text_buf = Vec::new();
        emit_jdk_fetch_output(&first, false, &mut text_buf).unwrap();
        let text = String::from_utf8(text_buf).unwrap();
        assert!(text.contains("temurin-21-linux-x64"));
        assert!(text.contains("javaHome:"));
        assert!(text.contains("javaExe:"));
        assert!(text.contains("sha256:"));
        assert!(text.contains("GPLv2+CE"));
        assert!(text.contains("next: rewind check --jdk-vendor temurin --jdk-version 21"));
        assert!(text.contains("next: rewind snapshot-doctor"));

        // Second fetch must hit cache without calling transport.
        let second =
            execute_jdk_fetch_with_transport(&args, root.path(), &FailingTransport).unwrap();
        assert_eq!(second.cache_hit, Some(true));
        assert_eq!(second.java_exe, first.java_exe);

        // Invalid spec (e.g., zulu-crac on macOS) fails validation before touching network.
        let invalid_args = JdkFetchArgs {
            version: Some(21),
            vendor: CliJdkVendor::ZuluCrac,
            os: Some(CliJdkOs::Macos),
            arch: Some(CliJdkArch::Arm64),
            list: false,
            json: false,
        };
        let err = execute_jdk_fetch_with_transport(&invalid_args, root.path(), &FailingTransport)
            .unwrap_err()
            .to_string();
        assert!(err.contains("--os linux"), "unexpected error: {err}");
    }

    #[test]
    fn execute_jdk_fetch_list_reports_cached_and_matrix_entries() {
        let root = tempdir().unwrap();
        let list_args = JdkFetchArgs {
            version: None,
            vendor: CliJdkVendor::Temurin,
            os: None,
            arch: None,
            list: true,
            json: true,
        };

        let empty_report =
            execute_jdk_fetch_with_transport(&list_args, root.path(), &FailingTransport).unwrap();
        assert_eq!(empty_report.mode, "list");
        assert!(empty_report.cached_toolchains.as_ref().unwrap().is_empty());
        assert_eq!(empty_report.matrix.as_ref().unwrap().len(), 6 * 6 * 2 * 2);
        assert!(empty_report
            .next
            .iter()
            .any(|n| n.contains("rewind jdk-fetch --vendor temurin --version 21")));

        // Fetch one toolchain into root, then re-run --list offline.
        let (bytes, sha) = create_mock_jdk_tar_gz(true);
        let api_url = "https://api.adoptium.net/v3/assets/feature_releases/21/ga?os=mac&architecture=aarch64&image_type=jdk&jvm_impl=hotspot&heap_size=normal&vendor=eclipse&page_size=1";
        let dl_url = "https://example.invalid/temurin-21-macos-arm64.tar.gz";
        let api_json = format!(
            r#"[{{"binaries":[{{"package":{{"link":"{dl_url}","checksum":"{sha}"}}}}]}}]"#
        );
        let transport = MockTransport::new()
            .with_text(api_url, api_json)
            .with_file(dl_url, bytes);
        let fetch_args = JdkFetchArgs {
            version: Some(21),
            vendor: CliJdkVendor::Temurin,
            os: Some(CliJdkOs::Macos),
            arch: Some(CliJdkArch::Arm64),
            list: false,
            json: false,
        };
        execute_jdk_fetch_with_transport(&fetch_args, root.path(), &transport).unwrap();

        let populated_report =
            execute_jdk_fetch_with_transport(&list_args, root.path(), &FailingTransport).unwrap();
        let cached = populated_report.cached_toolchains.as_ref().unwrap();
        assert_eq!(cached.len(), 1);
        assert_eq!(cached[0].cache_key, "temurin-21-macos-arm64");
        assert!(populated_report
            .matrix
            .as_ref()
            .unwrap()
            .iter()
            .any(|e| e.cache_key == "temurin-21-macos-arm64" && e.cached));
        assert!(populated_report
            .next
            .iter()
            .any(|n| n.contains("rewind check --jdk-vendor temurin --jdk-version 21")));

        let mut json_buf = Vec::new();
        emit_jdk_fetch_output(&populated_report, true, &mut json_buf).unwrap();
        let val: Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(val["cachedToolchains"].as_array().unwrap().len(), 1);
        assert_eq!(val["matrix"].as_array().unwrap().len(), 144);
        assert_eq!(val["next"].as_array().unwrap().len(), 2);
    }
}
