//! `rewind snapshot-doctor` CLI handler and capability report formatting.

use crate::pointers::{attach_next_json, print_next_pointers};
use anyhow::Result;
use clap::Args;
use rewind_cli_common::commands::{flush_ignoring_broken_pipe, write_line_ignoring_broken_pipe};
use rewind_core::jdk_toolchain::{default_toolchains_root, JdkArch};
use rewind_core::snapshot::{
    probe_snapshot_capabilities_with, CapabilityProber, HostCapabilityProber,
    SnapshotDoctorReport, ToolProbeStatus,
};
use std::io::Write;
use std::path::Path;

/// CLI arguments for `rewind snapshot-doctor`.
#[derive(Clone, Debug, Args)]
pub struct SnapshotDoctorArgs {
    /// Lima/vfkit/Colima VM instance name to inspect or recommend on macOS.
    #[arg(long, value_name = "NAME")]
    pub criu_vm: Option<String>,

    /// Emit machine-readable JSON (`SnapshotDoctorReport`) including `"next"` pointers.
    #[arg(long)]
    pub json: bool,
}

/// Probe snapshot capabilities using an explicit [`CapabilityProber`] and toolchains directory.
pub fn execute_snapshot_doctor_with(
    args: &SnapshotDoctorArgs,
    prober: &dyn CapabilityProber,
    toolchains_root: &Path,
) -> SnapshotDoctorReport {
    probe_snapshot_capabilities_with(
        prober,
        std::env::consts::OS,
        JdkArch::host_default(),
        args.criu_vm.as_deref(),
        toolchains_root,
    )
}

fn format_tool_status_line(label: &str, tool: &ToolProbeStatus) -> String {
    let state = if tool.available {
        "available"
    } else {
        "missing"
    };
    let mut extras = Vec::new();
    if let Some(path) = &tool.path {
        extras.push(format!("path={path}"));
    }
    if let Some(version) = &tool.version {
        extras.push(format!("version={version}"));
    }
    if let Some(license) = &tool.license {
        extras.push(format!("license={license}"));
    }
    if let Some(note) = &tool.note {
        extras.push(format!("note={note}"));
    }
    if extras.is_empty() {
        format!("  {label}: {state}")
    } else {
        format!("  {label}: {state} ({})", extras.join(", "))
    }
}

fn render_snapshot_doctor_lines(report: &SnapshotDoctorReport) -> Vec<String> {
    let mut lines = vec![
        format!(
            "snapshot-doctor: os={} arch={}",
            report.host_os, report.host_arch
        ),
        format!("cow_fs_supported: {}", report.cow_fs_supported),
        format!(
            "recommended_snapshot_mode: {}",
            report.recommended_snapshot_mode
        ),
        format!(
            "proprietary_runtimes_required: {}",
            report.proprietary_runtimes_required
        ),
        format!("linux_jdk_ready: {}", report.linux_jdk_ready),
    ];

    if let Some(runtime) = report.selected_macos_vm_runtime {
        lines.push(format!("selected_macos_vm_runtime: {runtime}"));
    }
    if let Some(vm) = &report.selected_criu_vm {
        lines.push(format!("selected_criu_vm: {vm}"));
    }
    if !report.lima_instances.is_empty() {
        lines.push(format!(
            "lima_instances ({}): {}",
            report.lima_instances.len(),
            report.lima_instances.join(", ")
        ));
    }

    lines.push("tools:".to_string());
    for (label, status) in [
        ("criu", &report.criu),
        ("limactl", &report.limactl),
        ("container", &report.apple_container),
        ("vfkit", &report.vfkit),
        ("firecracker", &report.firecracker),
        ("colima", &report.colima),
    ] {
        lines.push(format_tool_status_line(label, status));
    }

    lines.push(format!(
        "cached_toolchains ({}):",
        report.cached_toolchains.len()
    ));
    if report.cached_toolchains.is_empty() {
        lines.push("  (none)".to_string());
    } else {
        for key in &report.cached_toolchains {
            lines.push(format!("  - {key}"));
        }
    }

    if !report.diagnostics.is_empty() {
        lines.push(format!("diagnostics ({}):", report.diagnostics.len()));
        for diag in &report.diagnostics {
            lines.push(format!("  - {diag}"));
        }
    }

    lines
}

/// Write a [`SnapshotDoctorReport`] in either `--json` or human-readable text format.
pub fn write_snapshot_doctor_output(
    report: &SnapshotDoctorReport,
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json_mode {
        let val = attach_next_json(serde_json::to_value(report)?, report.next_commands.clone());
        write_line_ignoring_broken_pipe(
            out,
            format_args!("{}", serde_json::to_string_pretty(&val)?),
        )?;
        return flush_ignoring_broken_pipe(out);
    }

    for line in render_snapshot_doctor_lines(report) {
        if !write_line_ignoring_broken_pipe(out, format_args!("{line}"))? {
            return flush_ignoring_broken_pipe(out);
        }
    }
    print_next_pointers(out, &report.next_commands)?;
    flush_ignoring_broken_pipe(out)
}

/// CLI handler for `rewind snapshot-doctor`.
pub fn handle_snapshot_doctor(args: &SnapshotDoctorArgs) -> Result<i32> {
    let toolchains_root = default_toolchains_root();
    let report = execute_snapshot_doctor_with(args, &HostCapabilityProber, &toolchains_root);
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_snapshot_doctor_output(&report, args.json, &mut out)?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use rewind_core::jdk_toolchain::{JdkManifest, JdkOs, JdkSpec, JdkVendor, JDK_MANIFEST_FILENAME};
    use rewind_core::snapshot::SnapshotMode;
    use serde_json::Value;
    use std::collections::BTreeMap;
    use std::fs;
    use std::io::ErrorKind;
    use tempfile::tempdir;

    #[derive(Debug, Parser)]
    struct TestDoctorCli {
        #[command(flatten)]
        args: SnapshotDoctorArgs,
    }

    struct MockProber {
        tools: BTreeMap<String, ToolProbeStatus>,
        lima_instances: Vec<String>,
        cow_fs: bool,
    }

    impl MockProber {
        fn with_tools(
            available: &[(&str, &str, &str)],
            lima_instances: Vec<String>,
            cow_fs: bool,
        ) -> Self {
            let mut tools = BTreeMap::new();
            for (name, path, version) in available {
                tools.insert(
                    (*name).to_string(),
                    ToolProbeStatus {
                        name: (*name).to_string(),
                        available: true,
                        path: Some((*path).to_string()),
                        version: Some((*version).to_string()),
                        license: Some("Apache-2.0".to_string()),
                        note: None,
                    },
                );
            }
            Self {
                tools,
                lima_instances,
                cow_fs,
            }
        }
    }

    impl CapabilityProber for MockProber {
        fn probe_tool(&self, binary: &str) -> ToolProbeStatus {
            self.tools
                .get(binary)
                .cloned()
                .unwrap_or_else(|| ToolProbeStatus {
                    name: binary.to_string(),
                    available: false,
                    path: None,
                    version: None,
                    license: None,
                    note: None,
                })
        }

        fn list_lima_instances(&self) -> Vec<String> {
            self.lima_instances.clone()
        }

        fn probe_cow_fs(&self, _path: &Path) -> bool {
            self.cow_fs
        }
    }

    fn seed_cached_linux_jdk(toolchains_root: &Path, arch: JdkArch) -> String {
        let spec = JdkSpec::new(JdkVendor::ZuluCrac, 21, JdkOs::Linux, arch);
        let cache_key = spec.cache_key();
        let root_dir = toolchains_root.join(&cache_key);
        let bin_dir = root_dir.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let java_exe = bin_dir.join("java");
        fs::write(&java_exe, "#!/bin/sh\nexit 0\n").unwrap();
        let manifest = JdkManifest {
            vendor: spec.vendor,
            version: spec.version,
            os: spec.os,
            arch: spec.arch,
            sha256: "00".repeat(32),
            source_url: "https://example.invalid/zulu-crac.tar.gz".to_string(),
            fetched_at_utc: "2026-12-11T00:00:00Z".to_string(),
        };
        fs::write(
            root_dir.join(JDK_MANIFEST_FILENAME),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        cache_key
    }

    #[test]
    fn snapshot_doctor_args_parse_flags_and_defaults() {
        let default_cli = TestDoctorCli::try_parse_from(["snapshot-doctor"]).unwrap();
        assert_eq!(default_cli.args.criu_vm, None);
        assert!(!default_cli.args.json);

        let flagged_cli = TestDoctorCli::try_parse_from([
            "snapshot-doctor",
            "--criu-vm",
            "custom-criu-vm",
            "--json",
        ])
        .unwrap();
        assert_eq!(flagged_cli.args.criu_vm.as_deref(), Some("custom-criu-vm"));
        assert!(flagged_cli.args.json);
    }

    #[test]
    fn execute_snapshot_doctor_with_mock_prober_and_emit_json_and_text() {
        let dir = tempdir().unwrap();
        let cached_key = seed_cached_linux_jdk(dir.path(), JdkArch::host_default());

        let prober = MockProber::with_tools(
            &[
                ("limactl", "/opt/homebrew/bin/limactl", "1.0.3"),
                ("vfkit", "/opt/homebrew/bin/vfkit", "0.6.0"),
            ],
            vec!["default".to_string()],
            true,
        );
        let args = SnapshotDoctorArgs {
            criu_vm: Some("rewind-criu-custom".to_string()),
            json: false,
        };

        let report = execute_snapshot_doctor_with(&args, &prober, dir.path());
        assert!(!report.proprietary_runtimes_required);
        assert!(report.cow_fs_supported);
        assert!(report.linux_jdk_ready);
        assert_eq!(report.cached_toolchains, vec![cached_key.clone()]);
        assert!(report.limactl.available);
        assert!(report.vfkit.available);
        assert!(!report.criu.available);

        // JSON mode must serialize report fields and attach `"next"` array.
        let mut json_buf = Vec::new();
        write_snapshot_doctor_output(&report, true, &mut json_buf).unwrap();
        let json_str = String::from_utf8(json_buf).unwrap();
        let parsed: Value = serde_json::from_str(&json_str).unwrap();
        assert_eq!(parsed["cowFsSupported"], true);
        assert_eq!(parsed["proprietaryRuntimesRequired"], false);
        assert!(parsed["next"].is_array());
        assert_eq!(
            parsed["next"].as_array().unwrap().len(),
            report.next_commands.len()
        );

        // Text mode must render OS/arch, CoW, mode, proprietary flag, all 6 tools, toolchains, and next pointers.
        let mut text_buf = Vec::new();
        write_snapshot_doctor_output(&report, false, &mut text_buf).unwrap();
        let text = String::from_utf8(text_buf).unwrap();
        assert!(text.contains(&format!("os={}", report.host_os)), "{text}");
        assert!(text.contains(&format!("arch={}", report.host_arch)), "{text}");
        assert!(text.contains("cow_fs_supported: true"), "{text}");
        assert!(
            text.contains(&format!(
                "recommended_snapshot_mode: {}",
                report.recommended_snapshot_mode
            )),
            "{text}"
        );
        assert!(text.contains("proprietary_runtimes_required: false"), "{text}");
        for tool in ["criu:", "limactl:", "container:", "vfkit:", "firecracker:", "colima:"] {
            assert!(text.contains(tool), "missing tool '{tool}' in:\n{text}");
        }
        assert!(text.contains(&cached_key), "{text}");
        for cmd in &report.next_commands {
            assert!(text.contains(&format!("next: {cmd}")), "{text}");
        }
    }

    #[test]
    fn snapshot_doctor_text_output_includes_diagnostics_when_tools_missing() {
        let dir = tempdir().unwrap();
        let prober = MockProber::with_tools(&[], Vec::new(), false);
        let args = SnapshotDoctorArgs {
            criu_vm: None,
            json: false,
        };
        let report = execute_snapshot_doctor_with(&args, &prober, dir.path());
        assert_eq!(report.recommended_snapshot_mode, SnapshotMode::Turbo);
        assert!(!report.diagnostics.is_empty());
        // Install hints exist only for `check-build --vm-offline` on macOS; criu/vm are refused
        // modes and never get install hints.
        assert_eq!(!report.next_commands.is_empty(), cfg!(target_os = "macos"));
        assert!(report
            .next_commands
            .iter()
            .all(|c| !c.contains("criu") && !c.contains("vfkit")));

        let mut text_buf = Vec::new();
        write_snapshot_doctor_output(&report, false, &mut text_buf).unwrap();
        let text = String::from_utf8(text_buf).unwrap();
        assert!(text.contains("diagnostics ("), "{text}");
        assert!(text.contains("cached_toolchains (0):"), "{text}");
        assert!(text.contains("  (none)"), "{text}");
        assert!(
            text.contains("snapshot mode criu: detected tools: none; mode not implemented in this build"),
            "{text}"
        );
        assert!(
            text.contains("snapshot mode vm: detected tools: none; mode not implemented in this build"),
            "{text}"
        );
    }

    #[test]
    fn write_snapshot_doctor_output_ignores_broken_pipe() {
        struct BrokenPipeWriter;
        impl Write for BrokenPipeWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::from(ErrorKind::BrokenPipe))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::from(ErrorKind::BrokenPipe))
            }
        }

        let report = SnapshotDoctorReport::default();
        write_snapshot_doctor_output(&report, false, &mut BrokenPipeWriter).unwrap();
        write_snapshot_doctor_output(&report, true, &mut BrokenPipeWriter).unwrap();
    }
}
