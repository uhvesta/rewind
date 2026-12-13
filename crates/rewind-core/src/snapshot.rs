//! Pluggable keypoint snapshot backends, CRIU/CRaC orchestration, macOS
//! license-friendly Linux-VM bridge (`Lima`/`vz`, Apple `container`, `vfkit`,
//! `colima`), MicroVM CoW snapshot orchestration (`firecracker` / `vfkit`), and
//! `snapshot-doctor` host capability probing.

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::jdk_toolchain::{
    list_cached_toolchains, CachedJdkToolchain, JdkArch, JdkOs, JdkVendor,
};
use crate::schema::WorkerConfig;

/// Default Lima/VM instance name used by the macOS CRIU bridge.
pub const DEFAULT_CRIU_VM_NAME: &str = "rewind-criu";

/// Default workspace mount point inside a bridged Linux VM.
pub const DEFAULT_VM_WORKSPACE: &str = "/workspace";

/// Default toolchains mount point inside a bridged Linux VM.
pub const DEFAULT_VM_TOOLCHAINS_ROOT: &str = "/opt/rewind/toolchains";

/// Supported keypoint snapshot acceleration modes.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotMode {
    #[default]
    None,
    Turbo,
    Criu,
    Vm,
}

impl SnapshotMode {
    /// Canonical `snake_case` name for this snapshot mode.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Turbo => "turbo",
            Self::Criu => "criu",
            Self::Vm => "vm",
        }
    }

    /// Parse a snapshot mode name (case-insensitive).
    pub fn from_str_name(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "none" | "off" => Some(Self::None),
            "turbo" => Some(Self::Turbo),
            "criu" | "crac" => Some(Self::Criu),
            "vm" | "microvm" => Some(Self::Vm),
            _ => None,
        }
    }

    /// Returns `true` when an active snapshot/prefix mode is enabled.
    pub fn is_active(self) -> bool {
        !matches!(self, Self::None)
    }
}

impl fmt::Display for SnapshotMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SnapshotMode {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::from_str_name(s).ok_or_else(|| {
            anyhow!(
                "unsupported snapshot mode '{}'; expected one of: none, turbo, criu, vm",
                s.trim()
            )
        })
    }
}

/// User/CLI configuration controlling snapshot execution and JDK/VM overrides.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotRunConfig {
    #[serde(default)]
    pub mode: SnapshotMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub criu_vm: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threshold_steps: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turbo_prefix_until_step: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jdk_vendor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jdk_version: Option<u16>,
}

/// Process launch specification passed through a [`SnapshotBackend`].
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotCommandSpec {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
}

/// Request to capture a checkpoint at a keypoint `step`.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotCaptureRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub step: u64,
    pub checkpoint_dir: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vm_name: Option<String>,
}

/// Opaque handle describing a captured checkpoint artifact directory.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotHandle {
    pub mode: SnapshotMode,
    pub step: u64,
    pub artifact_dir: PathBuf,
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

/// Request to restore a checkpoint for a specific schedule seed / forced thread.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotRestoreRequest {
    pub seed: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forced_tid: Option<u32>,
    pub run_dir: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vm_name: Option<String>,
}

/// Outcome returned by [`SnapshotBackend::restore_checkpoint`].
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotRestoreOutcome {
    pub mode: SnapshotMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restored_pid: Option<u32>,
    pub detail: String,
}

/// Pluggable backend interface for keypoint snapshot/prefix acceleration.
pub trait SnapshotBackend: Send + Sync {
    /// Mode identifier for this backend.
    fn mode(&self) -> SnapshotMode;

    /// Human/machine backend name.
    fn name(&self) -> &'static str;

    /// Mutate `WorkerConfig` for prefix or checkpoint execution.
    fn prepare_worker_config(
        &self,
        config: &mut WorkerConfig,
        prefix_end: Option<u64>,
        threshold_steps: Option<u64>,
    ) -> Result<()>;

    /// Rewrite or validate the worker launch command for this backend.
    fn prepare_command(
        &self,
        cmd: &SnapshotCommandSpec,
        workspace_dir: &Path,
        cfg: &SnapshotRunConfig,
        toolchains_root: &Path,
    ) -> Result<SnapshotCommandSpec>;

    /// Capture a checkpoint at `req.step`.
    fn capture_checkpoint(&self, req: &SnapshotCaptureRequest) -> Result<SnapshotHandle>;

    /// Restore from `handle` for a new seed/forced-tid run.
    fn restore_checkpoint(
        &self,
        handle: &SnapshotHandle,
        req: &SnapshotRestoreRequest,
    ) -> Result<SnapshotRestoreOutcome>;
}

/// Construct the concrete [`SnapshotBackend`] implementation for `mode`.
pub fn backend_for_mode(mode: SnapshotMode) -> Box<dyn SnapshotBackend> {
    match mode {
        SnapshotMode::None => Box::new(NoneSnapshotBackend),
        SnapshotMode::Turbo => Box::new(TurboSnapshotBackend),
        SnapshotMode::Criu => Box::new(CriuSnapshotBackend),
        SnapshotMode::Vm => Box::new(VmSnapshotBackend),
    }
}

/// Why `mode` is refused by this build, or `None` when the mode is implemented.
///
/// `criu` and `vm` have library helpers (CRIU dump/restore arg builders, Lima/vfkit/Firecracker
/// payload builders, path mappers) but no run-lifecycle integration: no checkpoint is captured or
/// restored and no guest executes the worker, so running under those names would execute the
/// ordinary host worker while claiming snapshot acceleration.
pub fn snapshot_mode_not_implemented_reason(mode: SnapshotMode) -> Option<&'static str> {
    match mode {
        SnapshotMode::None | SnapshotMode::Turbo => None,
        SnapshotMode::Criu => Some(
            "--snapshot-mode criu is not implemented in this build: no CRIU checkpoint is ever captured or restored (no pause-at-step protocol, no restore handshake), so the mode gives no acceleration and would only run the worker on the host (or, on macOS, a differently configured Lima guest). Use `--snapshot-mode turbo` (in-process prefix replay; no process image) or `--snapshot-mode none`.",
        ),
        SnapshotMode::Vm => Some(
            "--snapshot-mode vm is not implemented in this build: microVM snapshot/restore has no guest execution and no restore handshake, so the worker would run on the host with only an environment variable set. Use `--snapshot-mode turbo` (in-process prefix replay; no process image) or `--snapshot-mode none`.",
        ),
    }
}

/// Validate an explicit turbo prefix end (`SnapshotRunConfig::turbo_prefix_until_step`).
///
/// Turbo replays the parent schedule verbatim up to the prefix end, so the end may not pass the
/// parent's recorded schedule, may not pass the fork point, and must stay strictly before the
/// forced step (the step whose thread choice the run exists to change). Invalid values are
/// rejected instead of being forwarded to the worker.
pub fn check_turbo_prefix_override(
    prefix_end: u64,
    parent_schedule_len: Option<u64>,
    fork_from_step: Option<u64>,
    forced_step: Option<u64>,
) -> Result<u64> {
    if let Some(len) = parent_schedule_len {
        if prefix_end > len {
            bail!(
                "turbo prefix end {prefix_end} exceeds the parent schedule length {len}; the prefix can only replay recorded steps"
            );
        }
    }
    if let Some(from) = fork_from_step {
        if prefix_end > from {
            bail!("turbo prefix end {prefix_end} is past the fork step {from}; it must be <= {from}");
        }
    }
    if let Some(forced) = forced_step {
        if prefix_end >= forced {
            bail!(
                "turbo prefix end {prefix_end} reaches the forced step {forced}; it must be < {forced} so the forced choice is scheduled, not replayed"
            );
        }
    }
    Ok(prefix_end)
}

/// Refuse snapshot modes this build does not implement (`criu`, `vm`) before anything launches.
///
/// Called by `runner::prepare_run_with_port_range` (fork, fork-sweep, prove, minimize, check) and
/// by the CRIU/VM backends' `prepare_command`/`prepare_worker_config` (check-build, bisect-tasks),
/// so every consumer refuses identically. `check-build --vm-offline` / `--criu-vm` guest execution
/// does not go through a snapshot backend and is unaffected.
pub fn ensure_mode_supported(mode: SnapshotMode) -> Result<()> {
    match snapshot_mode_not_implemented_reason(mode) {
        Some(reason) => bail!("{reason}"),
        None => Ok(()),
    }
}

/// No-op snapshot backend preserving 100% default unaccelerated execution.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct NoneSnapshotBackend;

impl SnapshotBackend for NoneSnapshotBackend {
    fn mode(&self) -> SnapshotMode {
        SnapshotMode::None
    }

    fn name(&self) -> &'static str {
        "none"
    }

    fn prepare_worker_config(
        &self,
        _config: &mut WorkerConfig,
        _prefix_end: Option<u64>,
        _threshold_steps: Option<u64>,
    ) -> Result<()> {
        Ok(())
    }

    fn prepare_command(
        &self,
        cmd: &SnapshotCommandSpec,
        _workspace_dir: &Path,
        _cfg: &SnapshotRunConfig,
        _toolchains_root: &Path,
    ) -> Result<SnapshotCommandSpec> {
        Ok(cmd.clone())
    }

    fn capture_checkpoint(&self, _req: &SnapshotCaptureRequest) -> Result<SnapshotHandle> {
        bail!("snapshot mode 'none' is inactive; cannot capture checkpoint")
    }

    fn restore_checkpoint(
        &self,
        _handle: &SnapshotHandle,
        _req: &SnapshotRestoreRequest,
    ) -> Result<SnapshotRestoreOutcome> {
        bail!("snapshot mode 'none' is inactive; cannot restore checkpoint")
    }
}

/// Deterministic fast-prefix replay backend (`turbo_prefix_until_step`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TurboSnapshotBackend;

impl SnapshotBackend for TurboSnapshotBackend {
    fn mode(&self) -> SnapshotMode {
        SnapshotMode::Turbo
    }

    fn name(&self) -> &'static str {
        "turbo"
    }

    fn prepare_worker_config(
        &self,
        config: &mut WorkerConfig,
        prefix_end: Option<u64>,
        threshold_steps: Option<u64>,
    ) -> Result<()> {
        if let Some(k) = prefix_end {
            if k > 0 && k >= threshold_steps.unwrap_or(0) {
                config.turbo_prefix_until_step = Some(k);
            }
        }
        Ok(())
    }

    fn prepare_command(
        &self,
        cmd: &SnapshotCommandSpec,
        _workspace_dir: &Path,
        _cfg: &SnapshotRunConfig,
        _toolchains_root: &Path,
    ) -> Result<SnapshotCommandSpec> {
        Ok(cmd.clone())
    }

    fn capture_checkpoint(&self, req: &SnapshotCaptureRequest) -> Result<SnapshotHandle> {
        fs::create_dir_all(&req.checkpoint_dir).with_context(|| {
            format!(
                "failed to create turbo checkpoint dir {}",
                req.checkpoint_dir.display()
            )
        })?;
        let mut metadata = BTreeMap::new();
        metadata.insert("turbo_prefix_until_step".to_string(), req.step.to_string());
        Ok(SnapshotHandle {
            mode: SnapshotMode::Turbo,
            step: req.step,
            artifact_dir: req.checkpoint_dir.clone(),
            metadata,
        })
    }

    fn restore_checkpoint(
        &self,
        handle: &SnapshotHandle,
        req: &SnapshotRestoreRequest,
    ) -> Result<SnapshotRestoreOutcome> {
        Ok(SnapshotRestoreOutcome {
            mode: SnapshotMode::Turbo,
            restored_pid: None,
            detail: format!(
                "turbo prefix replay up to step {} for seed {} (forced_tid={:?})",
                handle.step, req.seed, req.forced_tid
            ),
        })
    }
}

// ---------------------------------------------------------------------------
// CRIU control pipe handshake protocol
// ---------------------------------------------------------------------------

/// Line-delimited control message exchanged between Rewind orchestrator and a
/// checkpoint-aware JVM worker over a control pipe.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlMessage {
    SnapshotReady { step: u64 },
    Restore { seed: u64, forced_tid: Option<u32> },
}

impl fmt::Display for ControlMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SnapshotReady { step } => write!(f, "SNAPSHOT_READY {step}"),
            Self::Restore { seed, forced_tid } => match forced_tid {
                Some(tid) => write!(f, "RESTORE {seed} {tid}"),
                None => write!(f, "RESTORE {seed} none"),
            },
        }
    }
}

impl FromStr for ControlMessage {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            bail!("empty snapshot control message");
        }
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        match parts.as_slice() {
            ["SNAPSHOT_READY", step_raw] => {
                let step = step_raw.parse::<u64>().with_context(|| {
                    format!("invalid step '{}' in SNAPSHOT_READY control message", step_raw)
                })?;
                Ok(Self::SnapshotReady { step })
            }
            ["RESTORE", seed_raw, tid_raw] => {
                let seed = seed_raw.parse::<u64>().with_context(|| {
                    format!("invalid seed '{}' in RESTORE control message", seed_raw)
                })?;
                let forced_tid = parse_optional_tid(tid_raw)?;
                Ok(Self::Restore { seed, forced_tid })
            }
            _ => bail!("unrecognized snapshot control message '{}'", trimmed),
        }
    }
}

fn parse_optional_tid(raw: &str) -> Result<Option<u32>> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "none" | "-" | "null" => Ok(None),
        _ => {
            let tid = raw.trim().parse::<u32>().with_context(|| {
                format!("invalid forced_tid '{}' in RESTORE control message", raw)
            })?;
            Ok(Some(tid))
        }
    }
}

/// Read one line-delimited [`ControlMessage`] from `reader`.
pub fn read_control_message(reader: &mut dyn BufRead) -> Result<ControlMessage> {
    let mut line = String::new();
    let bytes = reader
        .read_line(&mut line)
        .context("failed to read snapshot control message")?;
    if bytes == 0 {
        bail!("unexpected EOF while reading snapshot control message");
    }
    ControlMessage::from_str(&line)
}

/// Write one line-delimited [`ControlMessage`] to `writer` and flush.
pub fn write_control_message(writer: &mut dyn Write, msg: &ControlMessage) -> Result<()> {
    writeln!(writer, "{msg}").context("failed to write snapshot control message")?;
    writer
        .flush()
        .context("failed to flush snapshot control message")?;
    Ok(())
}

/// Perform the orchestrator side of a CRIU/CRaC control pipe handshake:
/// waits for `SNAPSHOT_READY <step>`, sends `RESTORE <seed> <tid_or_none>`,
/// and returns the keypoint `step`.
pub fn handshake_pipe_restore(
    from_worker: &mut dyn BufRead,
    to_worker: &mut dyn Write,
    seed: u64,
    forced_tid: Option<u32>,
) -> Result<u64> {
    let step = match read_control_message(from_worker)? {
        ControlMessage::SnapshotReady { step } => step,
        other => {
            bail!(
                "expected SNAPSHOT_READY control message from worker, got '{}'",
                other
            )
        }
    };
    write_control_message(to_worker, &ControlMessage::Restore { seed, forced_tid })?;
    Ok(step)
}

// ---------------------------------------------------------------------------
// Linux native CRIU orchestrator
// ---------------------------------------------------------------------------

/// Build CLI arguments for `criu dump`.
pub fn build_criu_dump_args(pid: u32, images_dir: &Path, leave_running: bool) -> Vec<String> {
    let mut args = vec![
        "dump".to_string(),
        "--tree".to_string(),
        pid.to_string(),
        "--images-dir".to_string(),
        images_dir.display().to_string(),
        "--shell-job".to_string(),
    ];
    if leave_running {
        args.push("--leave-running".to_string());
    }
    args
}

/// Build CLI arguments for `criu restore`.
pub fn build_criu_restore_args(images_dir: &Path, pidfile: Option<&Path>) -> Vec<String> {
    let mut args = vec![
        "restore".to_string(),
        "--images-dir".to_string(),
        images_dir.display().to_string(),
        "--shell-job".to_string(),
    ];
    if let Some(pf) = pidfile {
        args.push("--pidfile".to_string());
        args.push(pf.display().to_string());
    }
    args
}

/// Abstraction over CRIU process invocation for host execution and cross-OS testing.
pub trait CriuExecutor: Send + Sync {
    /// Execute `criu dump` with `args`.
    fn dump(&self, args: &[String]) -> Result<()>;

    /// Execute `criu restore` with `args` and optionally read the restored PID from `pidfile`.
    fn restore(&self, args: &[String], pidfile: Option<&Path>) -> Result<Option<u32>>;
}

/// Host `criu` CLI executor.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SystemCriuExecutor;

impl CriuExecutor for SystemCriuExecutor {
    fn dump(&self, args: &[String]) -> Result<()> {
        run_criu_command(args)?;
        Ok(())
    }

    fn restore(&self, args: &[String], pidfile: Option<&Path>) -> Result<Option<u32>> {
        run_criu_command(args)?;
        match pidfile {
            Some(pf) if pf.is_file() => {
                let raw = fs::read_to_string(pf)
                    .with_context(|| format!("failed to read CRIU pidfile {}", pf.display()))?;
                let pid = raw.trim().parse::<u32>().with_context(|| {
                    format!(
                        "invalid PID '{}' in CRIU pidfile {}",
                        raw.trim(),
                        pf.display()
                    )
                })?;
                Ok(Some(pid))
            }
            _ => Ok(None),
        }
    }
}

fn run_criu_command(args: &[String]) -> Result<()> {
    let output = Command::new("criu").args(args).output().map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            anyhow!(
                "criu binary not found in PATH; install CRIU (e.g. `sudo apt-get install -y criu`) and run `rewind snapshot-doctor`"
            )
        } else {
            anyhow!("failed to invoke criu: {err}")
        }
    })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        bail!(
            "criu {:?} failed with status {}: stderr='{}' stdout='{}'",
            args,
            output.status,
            stderr.trim(),
            stdout.trim()
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// macOS license-friendly Linux-VM bridge
// ---------------------------------------------------------------------------

/// License-friendly Linux-on-macOS VM runtimes (strictly excluding proprietary
/// Docker Desktop, Parallels, and VMware).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MacosVmRuntime {
    /// Lima (`limactl`) with Apple Virtualization (`vz`) + VirtioFS (Apache-2.0).
    Lima,
    /// Apple `container` CLI (Apache-2.0).
    AppleContainer,
    /// `vfkit` lightweight Apple Virtualization runner (Apache-2.0).
    Vfkit,
    /// `colima` fallback (MIT).
    Colima,
}

impl MacosVmRuntime {
    /// Canonical `snake_case` identifier.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lima => "lima",
            Self::AppleContainer => "apple_container",
            Self::Vfkit => "vfkit",
            Self::Colima => "colima",
        }
    }

    /// Host CLI binary name for this runtime.
    pub fn binary_name(self) -> &'static str {
        match self {
            Self::Lima => "limactl",
            Self::AppleContainer => "container",
            Self::Vfkit => "vfkit",
            Self::Colima => "colima",
        }
    }

    /// Open-source SPDX license identifier.
    pub fn license_spdx(self) -> &'static str {
        match self {
            Self::Lima | Self::AppleContainer | Self::Vfkit => "Apache-2.0",
            Self::Colima => "MIT",
        }
    }
}

impl fmt::Display for MacosVmRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Condensed host tool availability snapshot used for runtime selection.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilitySnapshot {
    pub host_os: String,
    pub host_arch: JdkArch,
    pub criu_available: bool,
    pub limactl_available: bool,
    pub apple_container_available: bool,
    pub vfkit_available: bool,
    pub colima_available: bool,
    pub firecracker_available: bool,
    pub cow_fs_supported: bool,
    #[serde(default)]
    pub lima_instances: Vec<String>,
}

impl Default for CapabilitySnapshot {
    fn default() -> Self {
        Self {
            host_os: host_os_str().to_string(),
            host_arch: JdkArch::host_default(),
            criu_available: false,
            limactl_available: false,
            apple_container_available: false,
            vfkit_available: false,
            colima_available: false,
            firecracker_available: false,
            cow_fs_supported: false,
            lima_instances: Vec::new(),
        }
    }
}

/// Select the highest-priority license-friendly macOS Linux-VM runtime from a
/// capability probe: `Lima` -> `AppleContainer` -> `Vfkit` -> `Colima`.
pub fn select_macos_vm_runtime_from_probe(cap: &CapabilitySnapshot) -> Option<MacosVmRuntime> {
    if cap.limactl_available {
        Some(MacosVmRuntime::Lima)
    } else if cap.apple_container_available {
        Some(MacosVmRuntime::AppleContainer)
    } else if cap.vfkit_available {
        Some(MacosVmRuntime::Vfkit)
    } else if cap.colima_available {
        Some(MacosVmRuntime::Colima)
    } else {
        None
    }
}

/// Configuration wrapper representing an active macOS-to-Linux VM bridge.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MacosVmBridge {
    pub runtime: MacosVmRuntime,
    pub vm_name: String,
    pub host_workspace: PathBuf,
    pub vm_workspace: PathBuf,
    pub host_toolchains_root: PathBuf,
    pub vm_toolchains_root: PathBuf,
    pub linux_jdk: CachedJdkToolchain,
}

impl MacosVmBridge {
    /// Map a host workspace path into the mounted VM workspace path.
    pub fn map_workspace_path(&self, host_path: &Path) -> PathBuf {
        map_host_path_to_vm(host_path, &self.host_workspace, &self.vm_workspace)
    }

    /// Map a host toolchain path into the mounted VM toolchains path.
    pub fn map_toolchain_path(&self, host_path: &Path) -> PathBuf {
        map_host_toolchain_to_vm(
            host_path,
            &self.host_toolchains_root,
            &self.vm_toolchains_root,
        )
    }

    /// Wrap `inner_cmd` so it executes inside this Linux VM using `self.linux_jdk`.
    pub fn wrap_command(&self, inner_cmd: &SnapshotCommandSpec) -> SnapshotCommandSpec {
        build_vm_bridge_command(
            self.runtime,
            &self.vm_name,
            inner_cmd,
            &self.host_workspace,
            &self.vm_workspace,
            &self.linux_jdk,
        )
    }
}

/// Deterministically map `host_path` under `host_workspace` into `vm_workspace`.
pub fn map_host_path_to_vm(host_path: &Path, host_workspace: &Path, vm_workspace: &Path) -> PathBuf {
    remap_prefixed_path(host_path, host_workspace, vm_workspace)
}

/// Deterministically map a host JDK toolchain path under `host_toolchains_root`
/// into `vm_toolchains_root`.
pub fn map_host_toolchain_to_vm(
    host_path: &Path,
    host_toolchains_root: &Path,
    vm_toolchains_root: &Path,
) -> PathBuf {
    remap_prefixed_path(host_path, host_toolchains_root, vm_toolchains_root)
}

fn remap_prefixed_path(path: &Path, host_prefix: &Path, vm_prefix: &Path) -> PathBuf {
    if let Ok(rel) = path.strip_prefix(host_prefix) {
        return join_nonempty_rel(vm_prefix, rel);
    }
    let norm_path = normalize_lexical_path(path);
    let norm_prefix = normalize_lexical_path(host_prefix);
    if let Ok(rel) = norm_path.strip_prefix(&norm_prefix) {
        return join_nonempty_rel(vm_prefix, rel);
    }
    path.to_path_buf()
}

fn join_nonempty_rel(base: &Path, rel: &Path) -> PathBuf {
    if rel.as_os_str().is_empty() {
        base.to_path_buf()
    } else {
        base.join(rel)
    }
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(out.components().next_back(), Some(Component::RootDir) | None) {
                    out.pop();
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Select a cached `linux-<arch>` JDK toolchain for VM execution.
///
/// Maps host `arm64` -> `linux-arm64` and `x64` -> `linux-x64`, preferring
/// [`JdkVendor::ZuluCrac`] when `vendor_override` is `None` and falling back
/// to any cached `linux-<arch>` JDK.
pub fn select_linux_jdk_for_vm(
    toolchains_root: &Path,
    host_arch: JdkArch,
    vendor_override: Option<JdkVendor>,
    version_override: Option<u16>,
) -> Result<CachedJdkToolchain> {
    let cached = list_cached_toolchains(toolchains_root)?;
    let candidates: Vec<CachedJdkToolchain> = cached
        .into_iter()
        .filter(|tc| tc.spec.os == JdkOs::Linux && tc.spec.arch == host_arch)
        .filter(|tc| version_override.map_or(true, |v| tc.spec.version == v))
        .collect();

    if let Some(vendor) = vendor_override {
        let mut filtered: Vec<CachedJdkToolchain> = candidates
            .into_iter()
            .filter(|tc| tc.spec.vendor == vendor)
            .collect();
        filtered.sort_by_key(|tc| Reverse(tc.spec.version));
        if let Some(found) = filtered.into_iter().next() {
            return Ok(found);
        }
        bail!(
            "no cached Linux JDK matching vendor={} version={} os=linux arch={} in {}; run: rewind jdk-fetch --vendor zulu-crac --version 21 --os linux --arch {}",
            vendor,
            version_override.map_or_else(|| "any".to_string(), |v| v.to_string()),
            host_arch,
            toolchains_root.display(),
            host_arch
        );
    }

    let mut crac: Vec<CachedJdkToolchain> = candidates
        .iter()
        .filter(|tc| tc.spec.vendor == JdkVendor::ZuluCrac)
        .cloned()
        .collect();
    crac.sort_by_key(|tc| Reverse(tc.spec.version));
    if let Some(found) = crac.into_iter().next() {
        return Ok(found);
    }

    let mut fallback = candidates;
    fallback.sort_by_key(|tc| (tc.spec.vendor, Reverse(tc.spec.version)));
    if let Some(found) = fallback.into_iter().next() {
        return Ok(found);
    }

    bail!(
        "no cached Linux JDK found for linux-{} in {}; run: rewind jdk-fetch --vendor zulu-crac --version 21 --os linux --arch {}",
        host_arch,
        toolchains_root.display(),
        host_arch
    )
}

/// Generate a Lima YAML configuration using Apple Virtualization (`vz`) +
/// `virtiofs` mounts and CRIU/CRaC provisioning.
pub fn build_lima_criu_config_yaml(
    vm_name: &str,
    host_workspace: &Path,
    toolchains_root: &Path,
    arch: JdkArch,
) -> String {
    let lima_arch = match arch {
        JdkArch::Arm64 => "aarch64",
        JdkArch::X64 => "x86_64",
    };
    let ws = host_workspace.display();
    let tc = toolchains_root.display();
    format!(
        "# Rewind CRIU/CRaC Linux VM template ({vm_name}) — Apache-2.0 Lima + Apple vz\n\
vmType: \"vz\"\n\
arch: \"{lima_arch}\"\n\
mountType: \"virtiofs\"\n\
cpus: 4\n\
memory: \"4GiB\"\n\
images:\n\
  - location: \"https://cloud-images.ubuntu.com/releases/24.04/release/ubuntu-24.04-server-cloudimg-{arch_img}.img\"\n\
    arch: \"{lima_arch}\"\n\
mounts:\n\
  - location: \"{ws}\"\n\
    mountPoint: \"{DEFAULT_VM_WORKSPACE}\"\n\
    writable: true\n\
  - location: \"{tc}\"\n\
    mountPoint: \"{DEFAULT_VM_TOOLCHAINS_ROOT}\"\n\
    writable: false\n\
provision:\n\
  - mode: system\n\
    script: |\n\
      #!/usr/bin/env bash\n\
      set -euo pipefail\n\
      apt-get update -qq\n\
      apt-get install -y -qq criu\n\
      criu check || true\n\
      sysctl -w kernel.ns_last_pid=1000 || true\n",
        arch_img = match arch {
            JdkArch::Arm64 => "arm64",
            JdkArch::X64 => "amd64",
        }
    )
}

/// Wrap `inner_cmd` to run inside a macOS-hosted Linux VM using `runtime` and
/// the resolved `linux_jdk`.
pub fn build_vm_bridge_command(
    runtime: MacosVmRuntime,
    vm_name: &str,
    inner_cmd: &SnapshotCommandSpec,
    host_workspace: &Path,
    vm_workspace: &Path,
    linux_jdk: &CachedJdkToolchain,
) -> SnapshotCommandSpec {
    build_vm_bridge_command_inner(
        runtime,
        vm_name,
        inner_cmd,
        host_workspace,
        vm_workspace,
        Some(linux_jdk),
    )
}

fn build_vm_bridge_command_inner(
    runtime: MacosVmRuntime,
    vm_name: &str,
    inner_cmd: &SnapshotCommandSpec,
    host_workspace: &Path,
    vm_workspace: &Path,
    linux_jdk: Option<&CachedJdkToolchain>,
) -> SnapshotCommandSpec {
    let host_toolchains_root: PathBuf = match linux_jdk {
        Some(jdk) => jdk
            .root_dir
            .parent()
            .unwrap_or_else(|| Path::new("/"))
            .to_path_buf(),
        None => PathBuf::from("/"),
    };
    let vm_toolchains_root = Path::new(DEFAULT_VM_TOOLCHAINS_ROOT);

    let vm_cwd = inner_cmd
        .cwd
        .as_deref()
        .map(|cwd| map_host_path_to_vm(cwd, host_workspace, vm_workspace))
        .unwrap_or_else(|| vm_workspace.to_path_buf());

    let (vm_java_home, mapped_program) = match linux_jdk {
        Some(jdk) => {
            let java_home =
                map_host_toolchain_to_vm(&jdk.java_home, &host_toolchains_root, vm_toolchains_root);
            let java_exe =
                map_host_toolchain_to_vm(&jdk.java_exe, &host_toolchains_root, vm_toolchains_root);
            let prog = if is_java_program(&inner_cmd.program) {
                java_exe.display().to_string()
            } else {
                map_string_paths(
                    &inner_cmd.program,
                    host_workspace,
                    vm_workspace,
                    &host_toolchains_root,
                    vm_toolchains_root,
                )
            };
            (Some(java_home), prog)
        }
        None => {
            let vm_python = inner_cmd
                .env
                .iter()
                .find(|(k, _)| k == "REWIND_VM_PYTHON")
                .map(|(_, v)| v.trim())
                .filter(|v| !v.is_empty());
            let prog = if is_python_program(&inner_cmd.program) {
                vm_python.unwrap_or("python3").to_string()
            } else {
                map_string_paths(
                    &inner_cmd.program,
                    host_workspace,
                    vm_workspace,
                    &host_toolchains_root,
                    vm_toolchains_root,
                )
            };
            (None, prog)
        }
    };

    let mapped_args: Vec<String> = inner_cmd
        .args
        .iter()
        .map(|arg| {
            map_string_paths(
                arg,
                host_workspace,
                vm_workspace,
                &host_toolchains_root,
                vm_toolchains_root,
            )
        })
        .collect();

    let mut inner_tokens = Vec::with_capacity(4 + inner_cmd.env.len() + mapped_args.len());
    inner_tokens.push("env".to_string());
    if let Some(ref java_home) = vm_java_home {
        inner_tokens.push(format!("JAVA_HOME={}", java_home.display()));
    }

    let host_venv = if linux_jdk.is_none() {
        inner_cmd
            .env
            .iter()
            .find(|(k, _)| k == "VIRTUAL_ENV")
            .map(|(_, v)| v.trim().trim_end_matches('/').to_string())
            .filter(|v| !v.is_empty())
    } else {
        None
    };

    for (k, v) in &inner_cmd.env {
        if k == "JAVA_HOME" {
            continue;
        }
        if linux_jdk.is_none() && k == "VIRTUAL_ENV" {
            continue;
        }
        if linux_jdk.is_none() && k == "PATH" {
            let filtered_entries: Vec<String> = v
                .split(':')
                .filter(|entry| !entry.is_empty())
                .filter(|entry| {
                    let norm = entry.trim_end_matches('/');
                    host_venv.as_deref().is_none_or(|venv| {
                        norm != format!("{venv}/bin") && norm != format!("{venv}/Scripts")
                    })
                })
                .map(|entry| {
                    map_string_paths(
                        entry,
                        host_workspace,
                        vm_workspace,
                        &host_toolchains_root,
                        vm_toolchains_root,
                    )
                })
                .collect();
            if !filtered_entries.is_empty() {
                inner_tokens.push(format!("PATH={}", filtered_entries.join(":")));
            }
            continue;
        }
        let mapped_val = map_string_paths(
            v,
            host_workspace,
            vm_workspace,
            &host_toolchains_root,
            vm_toolchains_root,
        );
        inner_tokens.push(format!("{k}={mapped_val}"));
    }
    inner_tokens.push(mapped_program);
    inner_tokens.extend(mapped_args);

    let vm_cwd_str = vm_cwd.display().to_string();
    let (program, args) = match runtime {
        MacosVmRuntime::Lima => {
            let mut args = vec![
                "shell".to_string(),
                "--workdir".to_string(),
                vm_cwd_str,
                vm_name.to_string(),
                "--".to_string(),
            ];
            args.extend(inner_tokens);
            ("limactl".to_string(), args)
        }
        MacosVmRuntime::AppleContainer => {
            let mut args = vec![
                "exec".to_string(),
                "--workdir".to_string(),
                vm_cwd_str,
                vm_name.to_string(),
            ];
            args.extend(inner_tokens);
            ("container".to_string(), args)
        }
        MacosVmRuntime::Vfkit => {
            let mut args = vec![
                "--device".to_string(),
                format!(
                    "virtio-fs,sharedDir={},mountTag=workspace",
                    host_workspace.display()
                ),
                "--device".to_string(),
                format!(
                    "virtio-fs,sharedDir={},mountTag=toolchains",
                    host_toolchains_root.display()
                ),
                "--vm-name".to_string(),
                vm_name.to_string(),
                "--workdir".to_string(),
                vm_cwd_str,
                "--".to_string(),
            ];
            args.extend(inner_tokens);
            ("vfkit".to_string(), args)
        }
        MacosVmRuntime::Colima => {
            let mut args = vec![
                "ssh".to_string(),
                "--profile".to_string(),
                vm_name.to_string(),
                "--".to_string(),
                "cd".to_string(),
                vm_cwd_str,
                "&&".to_string(),
            ];
            args.extend(inner_tokens);
            ("colima".to_string(), args)
        }
    };

    SnapshotCommandSpec {
        program,
        args,
        env: vec![
            (
                "REWIND_VM_RUNTIME".to_string(),
                runtime.as_str().to_string(),
            ),
            ("REWIND_CRIU_VM".to_string(), vm_name.to_string()),
        ],
        cwd: Some(host_workspace.to_path_buf()),
    }
}

fn is_java_program(program: &str) -> bool {
    program == "java"
        || Path::new(program)
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == "java")
}

fn is_python_program(program: &str) -> bool {
    let name = Path::new(program)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(program);
    let lower = name.to_ascii_lowercase();
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    stem == "python"
        || stem == "python3"
        || stem.starts_with("python3.")
        || stem.starts_with("python2")
}

fn is_python_command(cmd: &SnapshotCommandSpec) -> bool {
    is_python_program(&cmd.program)
        || cmd
            .args
            .iter()
            .any(|arg| arg == "rewindpy.worker" || arg == "rewindpy.fork_server")
}

fn map_string_paths(
    input: &str,
    host_workspace: &Path,
    vm_workspace: &Path,
    host_toolchains_root: &Path,
    vm_toolchains_root: &Path,
) -> String {
    let as_path = Path::new(input);
    let mapped = map_host_path_to_vm(as_path, host_workspace, vm_workspace);
    if mapped != as_path {
        return mapped.display().to_string();
    }
    let tc_str = host_toolchains_root.to_string_lossy();
    if !tc_str.is_empty() && tc_str.as_ref() != "/" {
        let mapped_tc = map_host_toolchain_to_vm(as_path, host_toolchains_root, vm_toolchains_root);
        if mapped_tc != as_path {
            return mapped_tc.display().to_string();
        }
    }
    // Also support flag prefixes like `-cp=/host/workspace/...` or classpath lists.
    let ws_str = host_workspace.to_string_lossy();
    let vm_ws_str = vm_workspace.to_string_lossy();
    let vm_tc_str = vm_toolchains_root.to_string_lossy();
    let mut out = input.to_string();
    if !ws_str.is_empty() && out.contains(ws_str.as_ref()) {
        out = out.replace(ws_str.as_ref(), vm_ws_str.as_ref());
    }
    if !tc_str.is_empty() && tc_str.as_ref() != "/" && out.contains(tc_str.as_ref()) {
        out = out.replace(tc_str.as_ref(), vm_tc_str.as_ref());
    }
    out
}

/// CRIU/CRaC snapshot backend (native on Linux, bridged via open-source Linux VM
/// on macOS).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CriuSnapshotBackend;

impl CriuSnapshotBackend {
    /// Capture a CRIU checkpoint using an explicit [`CriuExecutor`].
    pub fn capture_with_executor(
        &self,
        req: &SnapshotCaptureRequest,
        executor: &dyn CriuExecutor,
    ) -> Result<SnapshotHandle> {
        let pid = req.pid.ok_or_else(|| {
            anyhow!("CRIU checkpoint capture requires a target process pid (pid was None)")
        })?;
        fs::create_dir_all(&req.checkpoint_dir).with_context(|| {
            format!(
                "failed to create CRIU checkpoint directory {}",
                req.checkpoint_dir.display()
            )
        })?;
        let args = build_criu_dump_args(pid, &req.checkpoint_dir, true);
        executor.dump(&args)?;

        let mut metadata = BTreeMap::new();
        metadata.insert("pid".to_string(), pid.to_string());
        if let Some(vm) = &req.vm_name {
            metadata.insert("vm_name".to_string(), vm.clone());
        }
        Ok(SnapshotHandle {
            mode: SnapshotMode::Criu,
            step: req.step,
            artifact_dir: req.checkpoint_dir.clone(),
            metadata,
        })
    }

    /// Restore a CRIU checkpoint using an explicit [`CriuExecutor`].
    pub fn restore_with_executor(
        &self,
        handle: &SnapshotHandle,
        req: &SnapshotRestoreRequest,
        executor: &dyn CriuExecutor,
    ) -> Result<SnapshotRestoreOutcome> {
        fs::create_dir_all(&req.run_dir).with_context(|| {
            format!(
                "failed to create CRIU restore run directory {}",
                req.run_dir.display()
            )
        })?;
        let pidfile = req.run_dir.join("criu-restored.pid");
        let args = build_criu_restore_args(&handle.artifact_dir, Some(&pidfile));
        let restored_pid = executor.restore(&args, Some(&pidfile))?;
        Ok(SnapshotRestoreOutcome {
            mode: SnapshotMode::Criu,
            restored_pid,
            detail: format!(
                "restored CRIU checkpoint at step {} for seed {} from {}",
                handle.step,
                req.seed,
                handle.artifact_dir.display()
            ),
        })
    }

    /// Refuses: `--snapshot-mode criu` is not implemented (see [`ensure_mode_supported`]).
    #[allow(clippy::too_many_arguments)]
    pub fn prepare_command_with(
        &self,
        cmd: &SnapshotCommandSpec,
        workspace_dir: &Path,
        cfg: &SnapshotRunConfig,
        toolchains_root: &Path,
        prober: &dyn CapabilityProber,
        host_os: &str,
        host_arch: JdkArch,
    ) -> Result<SnapshotCommandSpec> {
        ensure_mode_supported(SnapshotMode::Criu)?;
        self.build_guest_bridge_command_with(
            cmd,
            workspace_dir,
            cfg,
            toolchains_root,
            prober,
            host_os,
            host_arch,
        )
    }

    /// Library helper (no run path calls it): build the macOS Lima/container bridge command for
    /// `cmd`, or on Linux check that `criu` exists and return `cmd` unchanged. It does not
    /// capture or restore anything.
    #[allow(clippy::too_many_arguments)]
    pub fn build_guest_bridge_command_with(
        &self,
        cmd: &SnapshotCommandSpec,
        workspace_dir: &Path,
        cfg: &SnapshotRunConfig,
        toolchains_root: &Path,
        prober: &dyn CapabilityProber,
        host_os: &str,
        host_arch: JdkArch,
    ) -> Result<SnapshotCommandSpec> {
        let report = probe_snapshot_capabilities_with(
            prober,
            host_os,
            host_arch,
            cfg.criu_vm.as_deref(),
            toolchains_root,
        );
        if is_macos_os(host_os) {
            let cap = report.capability_snapshot();
            let runtime = select_macos_vm_runtime_from_probe(&cap).ok_or_else(|| {
                anyhow!(
                    "no license-friendly macOS Linux VM runtime found (checked limactl, container, vfkit, colima); install Lima (`brew install lima`) and run `rewind snapshot-doctor`"
                )
            })?;
            let vm_name = cfg
                .criu_vm
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(DEFAULT_CRIU_VM_NAME);
            if is_python_command(cmd) {
                return Ok(build_vm_bridge_command_inner(
                    runtime,
                    vm_name,
                    cmd,
                    workspace_dir,
                    Path::new(DEFAULT_VM_WORKSPACE),
                    None,
                ));
            }
            let vendor_override = cfg
                .jdk_vendor
                .as_deref()
                .map(JdkVendor::from_str)
                .transpose()?;
            let linux_jdk = select_linux_jdk_for_vm(
                toolchains_root,
                host_arch,
                vendor_override,
                cfg.jdk_version,
            )?;
            Ok(build_vm_bridge_command_inner(
                runtime,
                vm_name,
                cmd,
                workspace_dir,
                Path::new(DEFAULT_VM_WORKSPACE),
                Some(&linux_jdk),
            ))
        } else {
            if !report.criu.available {
                bail!(
                    "criu binary not found on Linux host; install CRIU (`sudo apt-get install -y criu`) and run `rewind snapshot-doctor`"
                );
            }
            Ok(cmd.clone())
        }
    }
}

impl SnapshotBackend for CriuSnapshotBackend {
    fn mode(&self) -> SnapshotMode {
        SnapshotMode::Criu
    }

    fn name(&self) -> &'static str {
        "criu"
    }

    fn prepare_worker_config(
        &self,
        _config: &mut WorkerConfig,
        _prefix_end: Option<u64>,
        _threshold_steps: Option<u64>,
    ) -> Result<()> {
        ensure_mode_supported(SnapshotMode::Criu)
    }

    fn prepare_command(
        &self,
        cmd: &SnapshotCommandSpec,
        workspace_dir: &Path,
        cfg: &SnapshotRunConfig,
        toolchains_root: &Path,
    ) -> Result<SnapshotCommandSpec> {
        self.prepare_command_with(
            cmd,
            workspace_dir,
            cfg,
            toolchains_root,
            global_host_capability_prober(),
            host_os_str(),
            JdkArch::host_default(),
        )
    }

    fn capture_checkpoint(&self, req: &SnapshotCaptureRequest) -> Result<SnapshotHandle> {
        ensure_mode_supported(SnapshotMode::Criu)?;
        self.capture_with_executor(req, &SystemCriuExecutor)
    }

    fn restore_checkpoint(
        &self,
        handle: &SnapshotHandle,
        req: &SnapshotRestoreRequest,
    ) -> Result<SnapshotRestoreOutcome> {
        ensure_mode_supported(SnapshotMode::Criu)?;
        self.restore_with_executor(handle, req, &SystemCriuExecutor)
    }
}

// ---------------------------------------------------------------------------
// MicroVM CoW snapshot orchestrator (Linux Firecracker + macOS vfkit/vz)
// ---------------------------------------------------------------------------

/// Copy-on-Write file clone strategy actually used by [`clone_file_cow`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CowCloneMethod {
    ApfsClonefile,
    Reflink,
    StandardCopy,
}

/// Clone `src` to `dst` using CoW (`cp -c` on macOS APFS, `cp --reflink=auto` on
/// Linux Btrfs/XFS) with an automatic `fs::copy` fallback.
pub fn clone_file_cow(src: &Path, dst: &Path) -> Result<CowCloneMethod> {
    if !src.is_file() {
        bail!(
            "CoW clone source '{}' does not exist or is not a regular file",
            src.display()
        );
    }
    if let Some(parent) = dst.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).with_context(|| {
                format!("failed to create destination dir {}", parent.display())
            })?;
        }
    }
    if dst.exists() {
        fs::remove_file(dst)
            .with_context(|| format!("failed to replace existing destination {}", dst.display()))?;
    }

    if cfg!(target_os = "macos") {
        if let Ok(status) = Command::new("cp").arg("-c").arg(src).arg(dst).status() {
            if status.success() {
                return Ok(CowCloneMethod::ApfsClonefile);
            }
        }
        let _ = fs::remove_file(dst);
    } else if cfg!(target_os = "linux") {
        if let Ok(status) = Command::new("cp")
            .arg("--reflink=auto")
            .arg(src)
            .arg(dst)
            .status()
        {
            if status.success() {
                return Ok(CowCloneMethod::Reflink);
            }
        }
        let _ = fs::remove_file(dst);
    }

    fs::copy(src, dst).with_context(|| {
        format!(
            "failed to copy '{}' to '{}'",
            src.display(),
            dst.display()
        )
    })?;
    Ok(CowCloneMethod::StandardCopy)
}

fn default_firecracker_snapshot_type() -> String {
    "Full".to_string()
}

/// Configuration for Linux Firecracker MicroVM snapshot creation and loading.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FirecrackerSnapshotConfig {
    pub socket_path: PathBuf,
    pub snapshot_path: PathBuf,
    pub mem_file_path: PathBuf,
    #[serde(default = "default_firecracker_snapshot_type")]
    pub snapshot_type: String,
    #[serde(default)]
    pub resume_vm: bool,
    #[serde(default)]
    pub enable_diff_snapshots: bool,
}

impl Default for FirecrackerSnapshotConfig {
    fn default() -> Self {
        Self {
            socket_path: PathBuf::from("/tmp/firecracker.socket"),
            snapshot_path: PathBuf::from("snapshot.bin"),
            mem_file_path: PathBuf::from("mem.bin"),
            snapshot_type: default_firecracker_snapshot_type(),
            resume_vm: true,
            enable_diff_snapshots: false,
        }
    }
}

/// Build the JSON payload for Firecracker `PUT /snapshot/create`.
pub fn build_firecracker_create_snapshot_payload(
    cfg: &FirecrackerSnapshotConfig,
) -> serde_json::Value {
    serde_json::json!({
        "snapshot_type": cfg.snapshot_type,
        "snapshot_path": cfg.snapshot_path.display().to_string(),
        "mem_file_path": cfg.mem_file_path.display().to_string(),
    })
}

/// Build the JSON payload for Firecracker `PUT /snapshot/load`.
pub fn build_firecracker_load_snapshot_payload(
    cfg: &FirecrackerSnapshotConfig,
) -> serde_json::Value {
    serde_json::json!({
        "snapshot_path": cfg.snapshot_path.display().to_string(),
        "mem_file_path": cfg.mem_file_path.display().to_string(),
        "enable_diff_snapshots": cfg.enable_diff_snapshots,
        "resume_vm": cfg.resume_vm,
    })
}

/// Configuration for macOS `vfkit` / Lima `vz` CoW snapshot orchestration.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VfkitSnapshotConfig {
    pub vm_name: String,
    pub disk_image: PathBuf,
    pub state_path: PathBuf,
    pub shared_workspace: PathBuf,
    pub cpus: u32,
    pub memory_mib: u32,
}

/// Build CLI arguments for launching `vfkit` with VirtioFS workspace sharing
/// and a block disk image.
pub fn build_vfkit_vm_args(cfg: &VfkitSnapshotConfig) -> Vec<String> {
    vec![
        "--cpus".to_string(),
        cfg.cpus.to_string(),
        "--memory".to_string(),
        cfg.memory_mib.to_string(),
        "--device".to_string(),
        format!("virtio-blk,path={}", cfg.disk_image.display()),
        "--device".to_string(),
        format!(
            "virtio-fs,sharedDir={},mountTag=workspace",
            cfg.shared_workspace.display()
        ),
    ]
}

/// Clone VM snapshot artifact files from `src_dir` to `dst_dir` using
/// [`clone_file_cow`].
pub fn clone_vm_snapshot_artifacts(
    src_dir: &Path,
    dst_dir: &Path,
    files: &[&str],
) -> Result<Vec<(String, CowCloneMethod)>> {
    fs::create_dir_all(dst_dir)
        .with_context(|| format!("failed to create VM clone dir {}", dst_dir.display()))?;
    let mut cloned = Vec::new();
    for file in files {
        let src = src_dir.join(file);
        if src.is_file() {
            let dst = dst_dir.join(file);
            let method = clone_file_cow(&src, &dst)?;
            cloned.push(((*file).to_string(), method));
        }
    }
    Ok(cloned)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct VmCheckpointDescriptor {
    step: u64,
    hypervisor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vm_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    firecracker_create: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    firecracker_load: Option<serde_json::Value>,
}

/// MicroVM CoW snapshot backend (`firecracker` on Linux, `vfkit`/`limactl` `vz`
/// on macOS).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct VmSnapshotBackend;

impl VmSnapshotBackend {
    /// Prepare a VM launch command with an explicit [`CapabilityProber`].
    pub fn prepare_command_with(
        &self,
        cmd: &SnapshotCommandSpec,
        _workspace_dir: &Path,
        _cfg: &SnapshotRunConfig,
        toolchains_root: &Path,
        prober: &dyn CapabilityProber,
        host_os: &str,
        host_arch: JdkArch,
    ) -> Result<SnapshotCommandSpec> {
        ensure_mode_supported(SnapshotMode::Vm)?;
        let hypervisor = ensure_vm_hypervisor_available(prober, host_os, host_arch, toolchains_root)?;
        let mut out = cmd.clone();
        out.env.push(("REWIND_VM_HYPERVISOR".to_string(), hypervisor.to_string()));
        Ok(out)
    }

    /// Capture MicroVM CoW snapshot metadata with an explicit [`CapabilityProber`].
    pub fn capture_checkpoint_with(
        &self,
        req: &SnapshotCaptureRequest,
        prober: &dyn CapabilityProber,
        host_os: &str,
        host_arch: JdkArch,
        toolchains_root: &Path,
    ) -> Result<SnapshotHandle> {
        ensure_mode_supported(SnapshotMode::Vm)?;
        let hypervisor = ensure_vm_hypervisor_available(prober, host_os, host_arch, toolchains_root)?;
        fs::create_dir_all(&req.checkpoint_dir).with_context(|| {
            format!(
                "failed to create VM checkpoint directory {}",
                req.checkpoint_dir.display()
            )
        })?;

        let (fc_create, fc_load) = if hypervisor == "firecracker" {
            let fc_cfg = FirecrackerSnapshotConfig {
                socket_path: req.checkpoint_dir.join("firecracker.socket"),
                snapshot_path: req.checkpoint_dir.join("snapshot.bin"),
                mem_file_path: req.checkpoint_dir.join("mem.bin"),
                snapshot_type: default_firecracker_snapshot_type(),
                resume_vm: true,
                enable_diff_snapshots: false,
            };
            (
                Some(build_firecracker_create_snapshot_payload(&fc_cfg)),
                Some(build_firecracker_load_snapshot_payload(&fc_cfg)),
            )
        } else {
            (None, None)
        };

        let descriptor = VmCheckpointDescriptor {
            step: req.step,
            hypervisor: hypervisor.to_string(),
            vm_name: req.vm_name.clone(),
            firecracker_create: fc_create,
            firecracker_load: fc_load,
        };
        let descriptor_path = req.checkpoint_dir.join("vm-checkpoint.json");
        fs::write(&descriptor_path, serde_json::to_string_pretty(&descriptor)?)
            .with_context(|| format!("failed to write {}", descriptor_path.display()))?;

        let mut metadata = BTreeMap::new();
        metadata.insert("hypervisor".to_string(), hypervisor.to_string());
        metadata.insert(
            "cow_fs_supported".to_string(),
            prober.probe_cow_fs(&req.checkpoint_dir).to_string(),
        );
        if let Some(vm) = &req.vm_name {
            metadata.insert("vm_name".to_string(), vm.clone());
        }

        Ok(SnapshotHandle {
            mode: SnapshotMode::Vm,
            step: req.step,
            artifact_dir: req.checkpoint_dir.clone(),
            metadata,
        })
    }

    /// Restore a MicroVM CoW checkpoint using [`clone_file_cow`] with an explicit
    /// [`CapabilityProber`].
    pub fn restore_checkpoint_with(
        &self,
        handle: &SnapshotHandle,
        req: &SnapshotRestoreRequest,
        prober: &dyn CapabilityProber,
        host_os: &str,
        host_arch: JdkArch,
        toolchains_root: &Path,
    ) -> Result<SnapshotRestoreOutcome> {
        ensure_mode_supported(SnapshotMode::Vm)?;
        let hypervisor = ensure_vm_hypervisor_available(prober, host_os, host_arch, toolchains_root)?;
        let cloned = clone_vm_snapshot_artifacts(
            &handle.artifact_dir,
            &req.run_dir,
            &[
                "vm-checkpoint.json",
                "snapshot.bin",
                "mem.bin",
                "disk.img",
                "vmstate.bin",
            ],
        )?;
        Ok(SnapshotRestoreOutcome {
            mode: SnapshotMode::Vm,
            restored_pid: None,
            detail: format!(
                "cloned {} CoW artifact(s) for {} MicroVM at step {} (seed={})",
                cloned.len(),
                hypervisor,
                handle.step,
                req.seed
            ),
        })
    }
}

fn ensure_vm_hypervisor_available(
    prober: &dyn CapabilityProber,
    host_os: &str,
    host_arch: JdkArch,
    toolchains_root: &Path,
) -> Result<&'static str> {
    let report = probe_snapshot_capabilities_with(prober, host_os, host_arch, None, toolchains_root);
    if is_macos_os(host_os) {
        if report.vfkit.available {
            Ok("vfkit")
        } else if report.limactl.available {
            Ok("limactl")
        } else {
            bail!(
                "neither `vfkit` nor `limactl` found on macOS host; run `brew install vfkit` or `brew install lima` and `rewind snapshot-doctor`"
            );
        }
    } else if report.firecracker.available {
        Ok("firecracker")
    } else {
        bail!(
            "`firecracker` MicroVM binary not found on Linux host; install firecracker and run `rewind snapshot-doctor`"
        );
    }
}

impl SnapshotBackend for VmSnapshotBackend {
    fn mode(&self) -> SnapshotMode {
        SnapshotMode::Vm
    }

    fn name(&self) -> &'static str {
        "vm"
    }

    fn prepare_worker_config(
        &self,
        _config: &mut WorkerConfig,
        _prefix_end: Option<u64>,
        _threshold_steps: Option<u64>,
    ) -> Result<()> {
        ensure_mode_supported(SnapshotMode::Vm)
    }

    fn prepare_command(
        &self,
        cmd: &SnapshotCommandSpec,
        workspace_dir: &Path,
        cfg: &SnapshotRunConfig,
        toolchains_root: &Path,
    ) -> Result<SnapshotCommandSpec> {
        self.prepare_command_with(
            cmd,
            workspace_dir,
            cfg,
            toolchains_root,
            global_host_capability_prober(),
            host_os_str(),
            JdkArch::host_default(),
        )
    }

    fn capture_checkpoint(&self, req: &SnapshotCaptureRequest) -> Result<SnapshotHandle> {
        self.capture_checkpoint_with(
            req,
            global_host_capability_prober(),
            host_os_str(),
            JdkArch::host_default(),
            req.checkpoint_dir.as_path(),
        )
    }

    fn restore_checkpoint(
        &self,
        handle: &SnapshotHandle,
        req: &SnapshotRestoreRequest,
    ) -> Result<SnapshotRestoreOutcome> {
        self.restore_checkpoint_with(
            handle,
            req,
            global_host_capability_prober(),
            host_os_str(),
            JdkArch::host_default(),
            req.run_dir.as_path(),
        )
    }
}

// ---------------------------------------------------------------------------
// `snapshot-doctor` capability probe
// ---------------------------------------------------------------------------

/// Probe result for a single host tool binary.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolProbeStatus {
    pub name: String,
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Full host diagnostic report produced by `rewind snapshot-doctor`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotDoctorReport {
    pub host_os: String,
    pub host_arch: JdkArch,
    pub proprietary_runtimes_required: bool,
    pub recommended_snapshot_mode: SnapshotMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_macos_vm_runtime: Option<MacosVmRuntime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_criu_vm: Option<String>,
    pub criu: ToolProbeStatus,
    pub limactl: ToolProbeStatus,
    pub apple_container: ToolProbeStatus,
    pub vfkit: ToolProbeStatus,
    pub firecracker: ToolProbeStatus,
    pub colima: ToolProbeStatus,
    #[serde(default)]
    pub lima_instances: Vec<String>,
    pub cow_fs_supported: bool,
    #[serde(default)]
    pub cached_toolchains: Vec<String>,
    pub linux_jdk_ready: bool,
    #[serde(default)]
    pub next_commands: Vec<String>,
    #[serde(default)]
    pub diagnostics: Vec<String>,
}

impl Default for SnapshotDoctorReport {
    fn default() -> Self {
        Self {
            host_os: host_os_str().to_string(),
            host_arch: JdkArch::host_default(),
            proprietary_runtimes_required: false,
            recommended_snapshot_mode: SnapshotMode::None,
            selected_macos_vm_runtime: None,
            selected_criu_vm: None,
            criu: ToolProbeStatus::default(),
            limactl: ToolProbeStatus::default(),
            apple_container: ToolProbeStatus::default(),
            vfkit: ToolProbeStatus::default(),
            firecracker: ToolProbeStatus::default(),
            colima: ToolProbeStatus::default(),
            lima_instances: Vec::new(),
            cow_fs_supported: false,
            cached_toolchains: Vec::new(),
            linux_jdk_ready: false,
            next_commands: Vec::new(),
            diagnostics: Vec::new(),
        }
    }
}

impl SnapshotDoctorReport {
    /// Extract a condensed [`CapabilitySnapshot`] for runtime selection helpers.
    pub fn capability_snapshot(&self) -> CapabilitySnapshot {
        CapabilitySnapshot {
            host_os: self.host_os.clone(),
            host_arch: self.host_arch,
            criu_available: self.criu.available,
            limactl_available: self.limactl.available,
            apple_container_available: self.apple_container.available,
            vfkit_available: self.vfkit.available,
            colima_available: self.colima.available,
            firecracker_available: self.firecracker.available,
            cow_fs_supported: self.cow_fs_supported,
            lima_instances: self.lima_instances.clone(),
        }
    }
}

/// Host capability probing abstraction for `snapshot-doctor` and unit tests.
pub trait CapabilityProber: Send + Sync {
    /// Probe whether `binary` exists on `PATH` and extract optional version info.
    fn probe_tool(&self, binary: &str) -> ToolProbeStatus;

    /// List configured Lima VM instance names.
    fn list_lima_instances(&self) -> Vec<String>;

    /// Probe whether Copy-on-Write clones (`cp -c` / `cp --reflink=always`) succeed
    /// on the filesystem containing `path`.
    fn probe_cow_fs(&self, path: &Path) -> bool;
}

/// Live host capability prober inspecting `PATH`, `limactl`, and CoW FS support.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HostCapabilityProber;

impl CapabilityProber for HostCapabilityProber {
    fn probe_tool(&self, binary: &str) -> ToolProbeStatus {
        let license = license_for_tool(binary).map(str::to_string);
        let Some(found) = find_executable_in_path(binary) else {
            return ToolProbeStatus {
                name: binary.to_string(),
                available: false,
                path: None,
                version: None,
                license,
                note: None,
            };
        };

        let version = probe_binary_version(&found, binary);
        ToolProbeStatus {
            name: binary.to_string(),
            available: true,
            path: Some(found.display().to_string()),
            version,
            license,
            note: None,
        }
    }

    fn list_lima_instances(&self) -> Vec<String> {
        let Ok(output) = Command::new("limactl").args(["list", "-q"]).output() else {
            return Vec::new();
        };
        if !output.status.success() {
            return Vec::new();
        }
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect()
    }

    fn probe_cow_fs(&self, path: &Path) -> bool {
        probe_host_cow_fs(path)
    }
}

/// Memoising wrapper around any [`CapabilityProber`] that caches tool probes,
/// Lima instance listings, and per-filesystem-ancestor CoW probes for the lifetime
/// of the wrapper (typically per process).
#[derive(Debug)]
pub struct CachedCapabilityProber<P: CapabilityProber> {
    inner: P,
    tools: std::sync::Mutex<std::collections::HashMap<String, ToolProbeStatus>>,
    lima_instances: std::sync::Mutex<Option<Vec<String>>>,
    cow_fs: std::sync::Mutex<std::collections::HashMap<PathBuf, bool>>,
}

impl<P: CapabilityProber> CachedCapabilityProber<P> {
    /// Wrap `inner` with an empty per-prober capability cache.
    pub fn new(inner: P) -> Self {
        Self {
            inner,
            tools: std::sync::Mutex::new(std::collections::HashMap::new()),
            lima_instances: std::sync::Mutex::new(None),
            cow_fs: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// Borrow the underlying [`CapabilityProber`].
    pub fn inner(&self) -> &P {
        &self.inner
    }

    /// Clear all cached tool, Lima instance, and CoW filesystem probe results.
    pub fn clear(&self) {
        self.tools.lock().unwrap_or_else(|e| e.into_inner()).clear();
        *self
            .lima_instances
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        self.cow_fs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

impl<P: CapabilityProber> CapabilityProber for CachedCapabilityProber<P> {
    fn probe_tool(&self, binary: &str) -> ToolProbeStatus {
        {
            let guard = self.tools.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = guard.get(binary) {
                return cached.clone();
            }
        }
        let probed = self.inner.probe_tool(binary);
        let mut guard = self.tools.lock().unwrap_or_else(|e| e.into_inner());
        guard.entry(binary.to_string()).or_insert(probed).clone()
    }

    fn list_lima_instances(&self) -> Vec<String> {
        {
            let guard = self
                .lima_instances
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = guard.as_ref() {
                return cached.clone();
            }
        }
        let instances = self.inner.list_lima_instances();
        let mut guard = self
            .lima_instances
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.get_or_insert_with(|| instances).clone()
    }

    fn probe_cow_fs(&self, path: &Path) -> bool {
        let key = existing_ancestor(path).unwrap_or_else(|| path.to_path_buf());
        {
            let guard = self.cow_fs.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(&cached) = guard.get(&key) {
                return cached;
            }
        }
        let supported = self.inner.probe_cow_fs(path);
        let mut guard = self.cow_fs.lock().unwrap_or_else(|e| e.into_inner());
        *guard.entry(key).or_insert(supported)
    }
}

fn license_for_tool(binary: &str) -> Option<&'static str> {
    match binary {
        "limactl" | "container" | "vfkit" | "firecracker" => Some("Apache-2.0"),
        "colima" => Some("MIT"),
        "criu" => Some("GPL-2.0"),
        _ => None,
    }
}

fn find_executable_in_path(binary: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if candidate.is_file() && is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

fn probe_binary_version(exe: &Path, binary: &str) -> Option<String> {
    let version_arg = if binary == "colima" {
        "version"
    } else {
        "--version"
    };
    let output = Command::new(exe).arg(version_arg).output().ok()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    stdout
        .lines()
        .chain(stderr.lines())
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
}

fn probe_host_cow_fs(path: &Path) -> bool {
    if !cfg!(any(target_os = "macos", target_os = "linux")) {
        return false;
    }
    let temp_dir = std::env::temp_dir();
    if let Some(parent) = existing_ancestor(path) {
        if let Some(supported) = probe_host_cow_fs_in_parent(&parent) {
            return supported;
        }
        if parent == temp_dir {
            return false;
        }
    }
    probe_host_cow_fs_in_parent(&temp_dir).unwrap_or(false)
}

fn probe_host_cow_fs_in_parent(parent: &Path) -> Option<bool> {
    static PROBE_SEQ: AtomicU64 = AtomicU64::new(0);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let probe_dir = parent.join(format!(
        ".rewind-cow-probe-{}-{nonce}-{seq}",
        std::process::id()
    ));
    if fs::create_dir_all(&probe_dir).is_err() {
        return None;
    }
    struct DirCleanup(PathBuf);
    impl Drop for DirCleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = DirCleanup(probe_dir.clone());

    let src = probe_dir.join("src.bin");
    let dst = probe_dir.join("dst.bin");
    if fs::write(&src, b"rewind-cow-probe").is_err() {
        return Some(false);
    }

    let flag = if cfg!(target_os = "macos") {
        "-c"
    } else {
        "--reflink=always"
    };
    Some(
        Command::new("cp")
            .arg(flag)
            .arg(&src)
            .arg(&dst)
            .status()
            .map(|s| s.success())
            .unwrap_or(false),
    )
}

fn existing_ancestor(path: &Path) -> Option<PathBuf> {
    let mut cur = Some(path);
    while let Some(p) = cur {
        if p.is_dir() {
            return Some(p.to_path_buf());
        }
        cur = p.parent();
    }
    None
}

fn host_os_str() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        std::env::consts::OS
    }
}

fn is_macos_os(host_os: &str) -> bool {
    matches!(
        host_os.trim().to_ascii_lowercase().as_str(),
        "macos" | "darwin" | "mac"
    )
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
struct SnapshotCapabilityCacheKey {
    host_os: String,
    host_arch: JdkArch,
    criu_vm: Option<String>,
    toolchains_root: PathBuf,
}

/// Thread-safe per-session/per-process cache of [`SnapshotDoctorReport`] results.
#[derive(Debug, Default)]
pub struct SnapshotCapabilityCache {
    reports: std::sync::Mutex<
        std::collections::HashMap<SnapshotCapabilityCacheKey, SnapshotDoctorReport>,
    >,
}

impl SnapshotCapabilityCache {
    /// Create an empty snapshot capability report cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Return a cached [`SnapshotDoctorReport`] for the normalized key, or probe
    /// using `prober` (outside the cache lock) and store the resulting report.
    pub fn get_or_probe_with(
        &self,
        prober: &dyn CapabilityProber,
        host_os: &str,
        host_arch: JdkArch,
        criu_vm: Option<&str>,
        toolchains_root: &Path,
    ) -> SnapshotDoctorReport {
        let key = SnapshotCapabilityCacheKey {
            host_os: if is_macos_os(host_os) {
                "macos".to_string()
            } else {
                host_os.trim().to_ascii_lowercase()
            },
            host_arch,
            criu_vm: criu_vm
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            toolchains_root: toolchains_root.to_path_buf(),
        };
        {
            let guard = self.reports.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = guard.get(&key) {
                return cached.clone();
            }
        }
        let report = probe_snapshot_capabilities_with(
            prober,
            host_os,
            host_arch,
            criu_vm,
            toolchains_root,
        );
        let mut guard = self.reports.lock().unwrap_or_else(|e| e.into_inner());
        guard.entry(key).or_insert(report).clone()
    }

    /// Number of cached [`SnapshotDoctorReport`] entries.
    pub fn len(&self) -> usize {
        self.reports
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    /// Returns `true` when the cache holds no reports.
    pub fn is_empty(&self) -> bool {
        self.reports
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }

    /// Clear all cached [`SnapshotDoctorReport`] entries.
    pub fn clear(&self) {
        self.reports
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

/// Process-wide memoised [`HostCapabilityProber`] so repeated snapshot preparations
/// do not re-spawn tool version checks, `limactl list`, or CoW probes every run.
pub fn global_host_capability_prober() -> &'static CachedCapabilityProber<HostCapabilityProber> {
    static PROBER: std::sync::OnceLock<CachedCapabilityProber<HostCapabilityProber>> =
        std::sync::OnceLock::new();
    PROBER.get_or_init(|| CachedCapabilityProber::new(HostCapabilityProber))
}

/// Process-wide cache of [`SnapshotDoctorReport`] results for live host probing.
pub fn global_snapshot_capability_cache() -> &'static SnapshotCapabilityCache {
    static CACHE: std::sync::OnceLock<SnapshotCapabilityCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(SnapshotCapabilityCache::new)
}

/// Probe host capabilities on the current machine for `rewind snapshot-doctor`.
pub fn probe_snapshot_capabilities(
    criu_vm: Option<&str>,
    toolchains_root: &Path,
) -> SnapshotDoctorReport {
    global_snapshot_capability_cache().get_or_probe_with(
        global_host_capability_prober(),
        host_os_str(),
        JdkArch::host_default(),
        criu_vm,
        toolchains_root,
    )
}

/// Probe host capabilities using an explicit [`CapabilityProber`] and target
/// OS/arch (used for deterministic cross-platform testing).
pub fn probe_snapshot_capabilities_with(
    prober: &dyn CapabilityProber,
    host_os: &str,
    host_arch: JdkArch,
    criu_vm: Option<&str>,
    toolchains_root: &Path,
) -> SnapshotDoctorReport {
    let normalized_os = if is_macos_os(host_os) {
        "macos".to_string()
    } else {
        host_os.trim().to_ascii_lowercase()
    };

    let criu = prober.probe_tool("criu");
    let limactl = prober.probe_tool("limactl");
    let apple_container = prober.probe_tool("container");
    let vfkit = prober.probe_tool("vfkit");
    let firecracker = prober.probe_tool("firecracker");
    let colima = prober.probe_tool("colima");

    let lima_instances = if limactl.available {
        prober.list_lima_instances()
    } else {
        Vec::new()
    };
    let cow_fs_supported = prober.probe_cow_fs(toolchains_root);

    let cached_toolchains = list_cached_toolchains(toolchains_root)
        .unwrap_or_default()
        .into_iter()
        .map(|tc| tc.cache_key)
        .collect::<Vec<_>>();
    let linux_jdk_ready = select_linux_jdk_for_vm(toolchains_root, host_arch, None, None).is_ok();

    let cap = CapabilitySnapshot {
        host_os: normalized_os.clone(),
        host_arch,
        criu_available: criu.available,
        limactl_available: limactl.available,
        apple_container_available: apple_container.available,
        vfkit_available: vfkit.available,
        colima_available: colima.available,
        firecracker_available: firecracker.available,
        cow_fs_supported,
        lima_instances: lima_instances.clone(),
    };

    let mut next_commands = Vec::new();
    let mut diagnostics = Vec::new();
    let selected_macos_vm_runtime = if is_macos_os(&normalized_os) {
        select_macos_vm_runtime_from_probe(&cap)
    } else {
        None
    };
    let selected_criu_vm = criu_vm
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            if is_macos_os(&normalized_os) && selected_macos_vm_runtime.is_some() {
                Some(DEFAULT_CRIU_VM_NAME.to_string())
            } else {
                None
            }
        });

    // `criu` and `vm` snapshot modes are refused by this build (see `ensure_mode_supported`), so
    // they are never recommended and no install hint is given for them. The macOS Lima/JDK hints
    // below serve `check-build --vm-offline`, which runs Gradle in a Linux guest.
    if is_macos_os(&normalized_os) {
        if selected_macos_vm_runtime.is_none() {
            push_unique_cmd(&mut next_commands, "brew install lima".to_string());
            diagnostics.push(
                "No open-source macOS Linux VM runtime found (only `check-build --vm-offline` needs one)".to_string(),
            );
        }
        if !linux_jdk_ready {
            push_unique_cmd(
                &mut next_commands,
                format!("rewind jdk-fetch --vendor zulu-crac --version 21 --os linux --arch {host_arch}"),
            );
            diagnostics.push(
                "No cached Linux JDK (only `check-build --vm-offline` needs one)".to_string(),
            );
        }
        if selected_macos_vm_runtime == Some(MacosVmRuntime::Lima) {
            let target_vm = selected_criu_vm.as_deref().unwrap_or(DEFAULT_CRIU_VM_NAME);
            if !lima_instances.iter().any(|inst| inst == target_vm) {
                push_unique_cmd(&mut next_commands, format!("limactl start --name {target_vm}"));
                diagnostics.push(format!(
                    "Lima instance '{target_vm}' not yet initialized; start it before `check-build --vm-offline` runs"
                ));
            }
        }
    }
    let detected = |tools: &[&ToolProbeStatus]| {
        let names: Vec<&str> = tools
            .iter()
            .filter(|t| t.available)
            .map(|t| t.name.as_str())
            .collect();
        if names.is_empty() {
            "none".to_string()
        } else {
            names.join(", ")
        }
    };
    diagnostics.push(format!(
        "snapshot mode criu: detected tools: {}; mode not implemented in this build (no checkpoint is captured or restored), `--snapshot-mode criu` is refused",
        detected(&[&criu, &limactl, &apple_container, &vfkit, &colima])
    ));
    diagnostics.push(format!(
        "snapshot mode vm: detected tools: {}; mode not implemented in this build (no guest execution, no restore handshake), `--snapshot-mode vm` is refused",
        detected(&[&vfkit, &limactl, &firecracker])
    ));
    diagnostics.push(
        "snapshot mode turbo: available (in-process prefix replay of the parent schedule; no process image is captured)"
            .to_string(),
    );
    let recommended_snapshot_mode = SnapshotMode::Turbo;

    SnapshotDoctorReport {
        host_os: normalized_os,
        host_arch,
        proprietary_runtimes_required: false,
        recommended_snapshot_mode,
        selected_macos_vm_runtime,
        selected_criu_vm,
        criu,
        limactl,
        apple_container,
        vfkit,
        firecracker,
        colima,
        lima_instances,
        cow_fs_supported,
        cached_toolchains,
        linux_jdk_ready,
        next_commands,
        diagnostics,
    }
}

fn push_unique_cmd(cmds: &mut Vec<String>, cmd: String) {
    if !cmds.iter().any(|existing| existing == &cmd) {
        cmds.push(cmd);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jdk_toolchain::{JdkManifest, JdkSpec, JDK_MANIFEST_FILENAME};
    use crate::schema::StrategyKind;
    use std::collections::HashMap;
    use std::io::Cursor;
    use std::sync::Mutex;
    use tempfile::tempdir;

    fn sample_worker_config() -> WorkerConfig {
        WorkerConfig {
            run_id: "run-1".to_string(),
            run_dir: "/tmp/run-1".to_string(),
            mode: "check".to_string(),
            strategy: StrategyKind::Pct,
            seed: 42,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 60_000_000_000,
            fork_from_step: None,
            parent_schedule_path: None,
            parent_events_path: None,
            target: "com.example.Test".to_string(),
            target_kind: "junit".to_string(),
            preempt_on: "sync".to_string(),
            debug: false,
            unmanaged_block_ms: 5000,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "sync".to_string(),
            virtual_cpus: 2,
            timezone: "UTC".to_string(),
            locale: "en-US".to_string(),
            clock_chaos: false,
            clock_epoch: None,
            clock_epoch_preset: None,
            listdir_shuffle: false,
            hermetic_fs: false,
            fail_on_unhermetic_fs: false,
            scrub_env: false,
            gc_chaos: false,
            test_order_seed: None,
            check_state_leak: false,
            detect_subprocess: false,
            detect_lock_cycles: false,
            detect_races: false,
            check_resource_leaks: false,
            cancel_chaos: false,
            seed_entropy: false,
            spurious_wakeups: false,
            stale_reads: false,
            timeout_chaos: false,
            interrupt_chaos: false,
            collection_shuffle: false,
            check_static_mutation: false,
            detect_port_leaks: false,
            detect_check_then_act: false,
            detect_fragile_asserts: false,
            shuffle_classpath: false,
            step_cost_ns: None,
            sleep_jitter_pct: None,
            fail_on_unmanaged: false,
            unmanaged_policy: None,
            executor_descriptors: None,
            queue_delay_max_ms: None,
            fault_specs: Vec::new(),
            sql_row_shuffle: false,
            detect_fs_case_mismatch: false,
            check_obstruction_freedom: false,
            tz_chaos: false,
            locale_chaos: false,
            fs_chaos: false,
            dns_chaos: false,
            net_record: false,
            net_replay: false,
            propagate_children: false,
            port_isolation: false,
            port_range_start: None,
            port_range_end: None,
            pass_fast: false,
            first_concurrent_step: None,
            last_concurrent_step: None,
            pct_horizon: None,
            conflict_sites: Vec::new(),
            forced_step: None,
            forced_tid: None,
            record_branch_points: false,
            turbo_prefix_until_step: None,
            protocol_version: None,
        }
    }

    fn create_mock_cached_jdk(
        toolchains_root: &Path,
        vendor: JdkVendor,
        version: u16,
        os: JdkOs,
        arch: JdkArch,
    ) -> CachedJdkToolchain {
        let spec = JdkSpec::new(vendor, version, os, arch);
        let cache_key = spec.cache_key();
        let root_dir = toolchains_root.join(&cache_key);
        let bin_dir = root_dir.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let java_exe = bin_dir.join("java");
        fs::write(&java_exe, "#!/bin/sh\necho mock-java\n").unwrap();

        let manifest = JdkManifest {
            vendor,
            version,
            os,
            arch,
            sha256: "0".repeat(64),
            source_url: format!("https://example.invalid/{cache_key}.tar.gz"),
            fetched_at_utc: "2026-01-01T00:00:00Z".to_string(),
        };
        fs::write(
            root_dir.join(JDK_MANIFEST_FILENAME),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();

        CachedJdkToolchain {
            spec,
            cache_key,
            root_dir: root_dir.clone(),
            java_home: root_dir,
            java_exe,
            manifest,
        }
    }

    struct MockProber {
        tools: HashMap<String, ToolProbeStatus>,
        lima_instances: Vec<String>,
        cow_fs: bool,
    }

    impl MockProber {
        fn empty() -> Self {
            Self {
                tools: HashMap::new(),
                lima_instances: Vec::new(),
                cow_fs: false,
            }
        }

        fn with_tool(mut self, name: &str, version: &str) -> Self {
            self.tools.insert(
                name.to_string(),
                ToolProbeStatus {
                    name: name.to_string(),
                    available: true,
                    path: Some(format!("/usr/local/bin/{name}")),
                    version: Some(version.to_string()),
                    license: license_for_tool(name).map(str::to_string),
                    note: None,
                },
            );
            self
        }

        fn with_lima_instances(mut self, instances: Vec<&str>) -> Self {
            self.lima_instances = instances.into_iter().map(str::to_string).collect();
            self
        }

        fn with_cow_fs(mut self, supported: bool) -> Self {
            self.cow_fs = supported;
            self
        }
    }

    impl CapabilityProber for MockProber {
        fn probe_tool(&self, binary: &str) -> ToolProbeStatus {
            self.tools.get(binary).cloned().unwrap_or(ToolProbeStatus {
                name: binary.to_string(),
                available: false,
                path: None,
                version: None,
                license: license_for_tool(binary).map(str::to_string),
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

    #[derive(Default)]
    struct MockCriuExecutor {
        dump_calls: Mutex<Vec<Vec<String>>>,
        restore_calls: Mutex<Vec<Vec<String>>>,
        restored_pid: Option<u32>,
    }

    impl CriuExecutor for MockCriuExecutor {
        fn dump(&self, args: &[String]) -> Result<()> {
            self.dump_calls.lock().unwrap().push(args.to_vec());
            Ok(())
        }

        fn restore(&self, args: &[String], pidfile: Option<&Path>) -> Result<Option<u32>> {
            self.restore_calls.lock().unwrap().push(args.to_vec());
            if let (Some(pf), Some(pid)) = (pidfile, self.restored_pid) {
                fs::write(pf, pid.to_string())?;
            }
            Ok(self.restored_pid)
        }
    }

    #[test]
    fn snapshot_mode_parsing_formatting_and_factory() {
        assert_eq!(SnapshotMode::default(), SnapshotMode::None);
        assert!(!SnapshotMode::None.is_active());
        for mode in [SnapshotMode::Turbo, SnapshotMode::Criu, SnapshotMode::Vm] {
            assert!(mode.is_active());
            let s = mode.to_string();
            assert_eq!(SnapshotMode::from_str(&s).unwrap(), mode);
            assert_eq!(
                SnapshotMode::from_str_name(&s.to_ascii_uppercase()).unwrap(),
                mode
            );
            let backend = backend_for_mode(mode);
            assert_eq!(backend.mode(), mode);
            assert_eq!(backend.name(), mode.as_str());
        }
        assert_eq!(SnapshotMode::from_str_name("none").unwrap(), SnapshotMode::None);
        assert!(SnapshotMode::from_str("invalid-mode").is_err());

        let cfg = SnapshotRunConfig {
            mode: SnapshotMode::Criu,
            criu_vm: Some("rewind-criu".to_string()),
            threshold_steps: Some(500),
            turbo_prefix_until_step: Some(250),
            jdk_vendor: Some("zulu-crac".to_string()),
            jdk_version: Some(21),
        };
        let json = serde_json::to_string(&cfg).unwrap();
        let roundtrip: SnapshotRunConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip, cfg);
    }

    #[test]
    fn none_and_turbo_backends_prepare_worker_config() {
        let mut cfg_none = sample_worker_config();
        let none_backend = backend_for_mode(SnapshotMode::None);
        none_backend
            .prepare_worker_config(&mut cfg_none, Some(150), Some(100))
            .unwrap();
        assert_eq!(cfg_none.turbo_prefix_until_step, None);
        assert!(none_backend
            .capture_checkpoint(&SnapshotCaptureRequest::default())
            .is_err());

        let turbo = TurboSnapshotBackend;
        let mut cfg_below = sample_worker_config();
        turbo
            .prepare_worker_config(&mut cfg_below, Some(99), Some(100))
            .unwrap();
        assert_eq!(cfg_below.turbo_prefix_until_step, None);

        let mut cfg_zero = sample_worker_config();
        turbo
            .prepare_worker_config(&mut cfg_zero, Some(0), None)
            .unwrap();
        assert_eq!(cfg_zero.turbo_prefix_until_step, None);

        let mut cfg_ok = sample_worker_config();
        turbo
            .prepare_worker_config(&mut cfg_ok, Some(250), Some(100))
            .unwrap();
        assert_eq!(cfg_ok.turbo_prefix_until_step, Some(250));

        let temp = tempdir().unwrap();
        let handle = turbo
            .capture_checkpoint(&SnapshotCaptureRequest {
                pid: None,
                step: 250,
                checkpoint_dir: temp.path().join("turbo-cp"),
                vm_name: None,
            })
            .unwrap();
        assert_eq!(handle.mode, SnapshotMode::Turbo);
        let outcome = turbo
            .restore_checkpoint(
                &handle,
                &SnapshotRestoreRequest {
                    seed: 7,
                    forced_tid: Some(3),
                    run_dir: temp.path().join("run"),
                    vm_name: None,
                },
            )
            .unwrap();
        assert_eq!(outcome.mode, SnapshotMode::Turbo);
        assert!(outcome.detail.contains("250"));
    }

    #[test]
    fn control_pipe_handshake_roundtrip_and_variants() {
        assert_eq!(
            ControlMessage::from_str("SNAPSHOT_READY 1024").unwrap(),
            ControlMessage::SnapshotReady { step: 1024 }
        );
        assert_eq!(
            ControlMessage::from_str("RESTORE 99 7").unwrap(),
            ControlMessage::Restore {
                seed: 99,
                forced_tid: Some(7)
            }
        );
        assert_eq!(
            ControlMessage::from_str("RESTORE 99 none").unwrap(),
            ControlMessage::Restore {
                seed: 99,
                forced_tid: None
            }
        );
        assert_eq!(
            ControlMessage::from_str("RESTORE 99 -").unwrap(),
            ControlMessage::Restore {
                seed: 99,
                forced_tid: None
            }
        );
        assert_eq!(
            ControlMessage::from_str("RESTORE 99 null").unwrap(),
            ControlMessage::Restore {
                seed: 99,
                forced_tid: None
            }
        );
        assert!(ControlMessage::from_str("UNKNOWN 1").is_err());

        let mut from_worker = Cursor::new(b"SNAPSHOT_READY 420\n".to_vec());
        let mut to_worker = Vec::new();
        let step = handshake_pipe_restore(&mut from_worker, &mut to_worker, 123, Some(4)).unwrap();
        assert_eq!(step, 420);
        assert_eq!(String::from_utf8(to_worker).unwrap(), "RESTORE 123 4\n");

        let mut from_worker2 = Cursor::new(b"SNAPSHOT_READY 50\n".to_vec());
        let mut to_worker2 = Vec::new();
        let step2 = handshake_pipe_restore(&mut from_worker2, &mut to_worker2, 7, None).unwrap();
        assert_eq!(step2, 50);
        assert_eq!(String::from_utf8(to_worker2).unwrap(), "RESTORE 7 none\n");
    }

    #[test]
    fn criu_dump_and_restore_args_and_mock_executor() {
        let img_dir = Path::new("/tmp/criu-imgs");
        assert_eq!(
            build_criu_dump_args(4321, img_dir, false),
            vec![
                "dump",
                "--tree",
                "4321",
                "--images-dir",
                "/tmp/criu-imgs",
                "--shell-job"
            ]
        );
        assert_eq!(
            build_criu_dump_args(4321, img_dir, true),
            vec![
                "dump",
                "--tree",
                "4321",
                "--images-dir",
                "/tmp/criu-imgs",
                "--shell-job",
                "--leave-running"
            ]
        );
        let pidfile = Path::new("/tmp/restored.pid");
        assert_eq!(
            build_criu_restore_args(img_dir, None),
            vec!["restore", "--images-dir", "/tmp/criu-imgs", "--shell-job"]
        );
        assert_eq!(
            build_criu_restore_args(img_dir, Some(pidfile)),
            vec![
                "restore",
                "--images-dir",
                "/tmp/criu-imgs",
                "--shell-job",
                "--pidfile",
                "/tmp/restored.pid"
            ]
        );

        let temp = tempdir().unwrap();
        let exec = MockCriuExecutor {
            restored_pid: Some(9876),
            ..Default::default()
        };
        let backend = CriuSnapshotBackend;
        let handle = backend
            .capture_with_executor(
                &SnapshotCaptureRequest {
                    pid: Some(4321),
                    step: 300,
                    checkpoint_dir: temp.path().join("cp"),
                    vm_name: None,
                },
                &exec,
            )
            .unwrap();
        assert_eq!(handle.mode, SnapshotMode::Criu);
        assert_eq!(exec.dump_calls.lock().unwrap().len(), 1);

        let outcome = backend
            .restore_with_executor(
                &handle,
                &SnapshotRestoreRequest {
                    seed: 55,
                    forced_tid: Some(2),
                    run_dir: temp.path().join("run-55"),
                    vm_name: None,
                },
                &exec,
            )
            .unwrap();
        assert_eq!(outcome.restored_pid, Some(9876));
        assert_eq!(exec.restore_calls.lock().unwrap().len(), 1);
    }

    #[test]
    fn macos_vm_bridge_priority_path_mapping_and_linux_jdk_selection() {
        // Priority: Lima -> AppleContainer -> Vfkit -> Colima (no proprietary runtimes).
        let mut cap = CapabilitySnapshot {
            host_os: "macos".to_string(),
            host_arch: JdkArch::Arm64,
            limactl_available: true,
            apple_container_available: true,
            vfkit_available: true,
            colima_available: true,
            ..Default::default()
        };
        assert_eq!(
            select_macos_vm_runtime_from_probe(&cap),
            Some(MacosVmRuntime::Lima)
        );
        cap.limactl_available = false;
        assert_eq!(
            select_macos_vm_runtime_from_probe(&cap),
            Some(MacosVmRuntime::AppleContainer)
        );
        cap.apple_container_available = false;
        assert_eq!(
            select_macos_vm_runtime_from_probe(&cap),
            Some(MacosVmRuntime::Vfkit)
        );
        cap.vfkit_available = false;
        assert_eq!(
            select_macos_vm_runtime_from_probe(&cap),
            Some(MacosVmRuntime::Colima)
        );
        cap.colima_available = false;
        assert_eq!(select_macos_vm_runtime_from_probe(&cap), None);

        // Path mapping
        let host_ws = Path::new("/Users/dev/project");
        let vm_ws = Path::new("/workspace");
        assert_eq!(
            map_host_path_to_vm(Path::new("/Users/dev/project/target/classes"), host_ws, vm_ws),
            PathBuf::from("/workspace/target/classes")
        );
        assert_eq!(
            map_host_path_to_vm(Path::new("/Users/dev/project"), host_ws, vm_ws),
            PathBuf::from("/workspace")
        );
        assert_eq!(
            map_host_toolchain_to_vm(
                Path::new("/Users/dev/.rewind/toolchains/zulu-crac-21-linux-arm64/bin/java"),
                Path::new("/Users/dev/.rewind/toolchains"),
                Path::new("/opt/rewind/toolchains"),
            ),
            PathBuf::from("/opt/rewind/toolchains/zulu-crac-21-linux-arm64/bin/java")
        );

        // Linux JDK selection: prefers ZuluCrac, falls back to any linux-<arch>, clear error on miss.
        let tc_dir = tempdir().unwrap();
        let miss_err = select_linux_jdk_for_vm(tc_dir.path(), JdkArch::Arm64, None, None)
            .unwrap_err()
            .to_string();
        assert!(miss_err.contains("rewind jdk-fetch --vendor zulu-crac --version 21 --os linux --arch arm64"));

        // Install macOS JDK (must be ignored) + Linux Temurin fallback
        create_mock_cached_jdk(
            tc_dir.path(),
            JdkVendor::Temurin,
            21,
            JdkOs::Macos,
            JdkArch::Arm64,
        );
        create_mock_cached_jdk(
            tc_dir.path(),
            JdkVendor::Temurin,
            21,
            JdkOs::Linux,
            JdkArch::Arm64,
        );
        let fallback = select_linux_jdk_for_vm(tc_dir.path(), JdkArch::Arm64, None, None).unwrap();
        assert_eq!(fallback.spec.vendor, JdkVendor::Temurin);
        assert_eq!(fallback.spec.os, JdkOs::Linux);

        // Now add ZuluCrac: must win over Temurin
        create_mock_cached_jdk(
            tc_dir.path(),
            JdkVendor::ZuluCrac,
            21,
            JdkOs::Linux,
            JdkArch::Arm64,
        );
        let preferred =
            select_linux_jdk_for_vm(tc_dir.path(), JdkArch::Arm64, None, None).unwrap();
        assert_eq!(preferred.spec.vendor, JdkVendor::ZuluCrac);
        assert_eq!(preferred.spec.os, JdkOs::Linux);
        assert_eq!(preferred.spec.arch, JdkArch::Arm64);

        // Lima YAML generation
        let yaml = build_lima_criu_config_yaml(
            "rewind-criu",
            host_ws,
            tc_dir.path(),
            JdkArch::Arm64,
        );
        assert!(yaml.contains("vmType: \"vz\""));
        assert!(yaml.contains("mountType: \"virtiofs\""));
        assert!(yaml.contains("criu"));

        // Command wrapping via Lima bridge
        let inner = SnapshotCommandSpec {
            program: "/Users/dev/project/.rewind/macos-java".to_string(),
            args: vec![
                "-cp".to_string(),
                "/Users/dev/project/build/classes".to_string(),
                "com.example.Main".to_string(),
            ],
            env: vec![("CLASSPATH".to_string(), "/Users/dev/project/lib/*".to_string())],
            cwd: Some(PathBuf::from("/Users/dev/project/sub")),
        };
        let bridged = build_vm_bridge_command(
            MacosVmRuntime::Lima,
            "rewind-criu",
            &inner,
            host_ws,
            vm_ws,
            &preferred,
        );
        assert_eq!(bridged.program, "limactl");
        assert!(bridged.args.contains(&"/workspace/sub".to_string()));
        assert!(bridged.args.contains(&"/workspace/build/classes".to_string()));
        assert!(bridged
            .args
            .iter()
            .any(|a| a.contains("JAVA_HOME=/opt/rewind/toolchains/zulu-crac-21-linux-arm64")));
        assert!(!bridged.program.contains("docker"));

        // Java program replacement with VM Linux JDK executable
        let java_inner = SnapshotCommandSpec {
            program: "java".to_string(),
            args: vec!["-version".to_string()],
            env: Vec::new(),
            cwd: Some(host_ws.to_path_buf()),
        };
        let bridged_java = build_vm_bridge_command(
            MacosVmRuntime::AppleContainer,
            "rewind-criu",
            &java_inner,
            host_ws,
            vm_ws,
            &preferred,
        );
        assert_eq!(bridged_java.program, "container");
        assert!(bridged_java
            .args
            .contains(&"/opt/rewind/toolchains/zulu-crac-21-linux-arm64/bin/java".to_string()));
    }

    #[test]
    fn criu_prepare_command_with_macos_and_linux_probes() {
        let tc_dir = tempdir().unwrap();
        let ws = tempdir().unwrap();
        create_mock_cached_jdk(
            tc_dir.path(),
            JdkVendor::ZuluCrac,
            21,
            JdkOs::Linux,
            JdkArch::Arm64,
        );
        let cmd = SnapshotCommandSpec {
            program: "java".to_string(),
            args: vec!["-jar".to_string(), ws.path().join("app.jar").display().to_string()],
            env: Vec::new(),
            cwd: Some(ws.path().to_path_buf()),
        };
        let cfg = SnapshotRunConfig {
            mode: SnapshotMode::Criu,
            criu_vm: Some("custom-vm".to_string()),
            ..Default::default()
        };

        let mac_prober = MockProber::empty()
            .with_tool("limactl", "limactl version 1.0.0")
            .with_lima_instances(vec!["custom-vm"]);
        // The CRIU snapshot mode refuses even when Lima and a Linux JDK are present.
        let refused = CriuSnapshotBackend
            .prepare_command_with(
                &cmd,
                ws.path(),
                &cfg,
                tc_dir.path(),
                &mac_prober,
                "macos",
                JdkArch::Arm64,
            )
            .unwrap_err()
            .to_string();
        assert!(refused.contains("--snapshot-mode criu is not implemented"), "{refused}");
        let prepared = CriuSnapshotBackend
            .build_guest_bridge_command_with(
                &cmd,
                ws.path(),
                &cfg,
                tc_dir.path(),
                &mac_prober,
                "macos",
                JdkArch::Arm64,
            )
            .unwrap();
        assert_eq!(prepared.program, "limactl");
        assert!(prepared.args.contains(&"custom-vm".to_string()));
        assert!(prepared.args.contains(&"/workspace/app.jar".to_string()));

        let linux_missing = MockProber::empty();
        let err = CriuSnapshotBackend
            .build_guest_bridge_command_with(
                &cmd,
                ws.path(),
                &cfg,
                tc_dir.path(),
                &linux_missing,
                "linux",
                JdkArch::X64,
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("rewind snapshot-doctor"));
    }

    #[test]
    fn vm_firecracker_vfkit_and_cow_clone_orchestration() {
        let fc_cfg = FirecrackerSnapshotConfig {
            socket_path: PathBuf::from("/tmp/fc.sock"),
            snapshot_path: PathBuf::from("/tmp/snap.bin"),
            mem_file_path: PathBuf::from("/tmp/mem.bin"),
            snapshot_type: "Full".to_string(),
            resume_vm: true,
            enable_diff_snapshots: false,
        };
        let create_payload = build_firecracker_create_snapshot_payload(&fc_cfg);
        assert_eq!(create_payload["snapshot_type"], "Full");
        assert_eq!(create_payload["snapshot_path"], "/tmp/snap.bin");
        assert_eq!(create_payload["mem_file_path"], "/tmp/mem.bin");

        let load_payload = build_firecracker_load_snapshot_payload(&fc_cfg);
        assert_eq!(load_payload["snapshot_path"], "/tmp/snap.bin");
        assert_eq!(load_payload["mem_file_path"], "/tmp/mem.bin");
        assert_eq!(load_payload["resume_vm"], true);
        assert_eq!(load_payload["enable_diff_snapshots"], false);

        let vfkit_args = build_vfkit_vm_args(&VfkitSnapshotConfig {
            vm_name: "rewind-vm".to_string(),
            disk_image: PathBuf::from("/tmp/root.img"),
            state_path: PathBuf::from("/tmp/state.bin"),
            shared_workspace: PathBuf::from("/tmp/ws"),
            cpus: 2,
            memory_mib: 2048,
        });
        assert!(vfkit_args.contains(&"virtio-blk,path=/tmp/root.img".to_string()));
        assert!(vfkit_args.contains(&"virtio-fs,sharedDir=/tmp/ws,mountTag=workspace".to_string()));

        // CoW file clone and artifact cloning
        let dir = tempdir().unwrap();
        let cp_dir = dir.path().join("cp");
        let run_dir = dir.path().join("run");
        fs::create_dir_all(&cp_dir).unwrap();
        fs::write(cp_dir.join("snapshot.bin"), b"snapshot-bytes").unwrap();
        fs::write(cp_dir.join("mem.bin"), b"memory-bytes").unwrap();

        let method = clone_file_cow(&cp_dir.join("snapshot.bin"), &dir.path().join("single.bin")).unwrap();
        if cfg!(target_os = "macos") {
            assert!(matches!(
                method,
                CowCloneMethod::ApfsClonefile | CowCloneMethod::StandardCopy
            ));
        }
        assert_eq!(
            fs::read(dir.path().join("single.bin")).unwrap(),
            b"snapshot-bytes"
        );

        // Library helper: CoW-clone named artifacts (missing ones are skipped).
        let cloned = clone_vm_snapshot_artifacts(&cp_dir, &run_dir, &["snapshot.bin", "mem.bin", "disk.img"])
            .unwrap();
        assert_eq!(cloned.len(), 2);
        assert!(run_dir.join("snapshot.bin").is_file());

        // The VM backend refuses capture/restore even with firecracker on the host: no guest is
        // launched and no snapshot is taken, so writing a descriptor would claim a checkpoint.
        let linux_fc_prober = MockProber::empty()
            .with_tool("firecracker", "firecracker v1.9.0")
            .with_cow_fs(true);
        let vm_backend = VmSnapshotBackend;
        let err = vm_backend
            .capture_checkpoint_with(
                &SnapshotCaptureRequest {
                    pid: None,
                    step: 800,
                    checkpoint_dir: cp_dir.clone(),
                    vm_name: Some("fc-test".to_string()),
                },
                &linux_fc_prober,
                "linux",
                JdkArch::X64,
                dir.path(),
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("--snapshot-mode vm is not implemented"), "{err}");
        assert!(!cp_dir.join("vm-checkpoint.json").exists());
        let handle = SnapshotHandle {
            mode: SnapshotMode::Vm,
            step: 800,
            artifact_dir: cp_dir,
            metadata: BTreeMap::new(),
        };
        let err = vm_backend
            .restore_checkpoint_with(
                &handle,
                &SnapshotRestoreRequest {
                    seed: 11,
                    forced_tid: None,
                    run_dir: dir.path().join("run-2"),
                    vm_name: None,
                },
                &linux_fc_prober,
                "linux",
                JdkArch::X64,
                dir.path(),
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("not implemented"), "{err}");
    }

    #[test]
    fn turbo_prefix_override_is_checked_against_parent_fork_and_forced_step() {
        assert_eq!(check_turbo_prefix_override(40, Some(100), Some(50), Some(60)).unwrap(), 40);
        assert_eq!(check_turbo_prefix_override(59, None, None, Some(60)).unwrap(), 59);
        let err = check_turbo_prefix_override(101, Some(100), None, None).unwrap_err().to_string();
        assert!(err.contains("exceeds the parent schedule length 100"), "{err}");
        let err = check_turbo_prefix_override(51, Some(100), Some(50), None).unwrap_err().to_string();
        assert!(err.contains("past the fork step 50"), "{err}");
        for bad in [60, 61] {
            let err = check_turbo_prefix_override(bad, Some(100), None, Some(60))
                .unwrap_err()
                .to_string();
            assert!(err.contains("reaches the forced step 60"), "{err}");
        }
    }

    #[test]
    fn criu_and_vm_modes_refuse_at_every_backend_entry_point() {
        assert!(ensure_mode_supported(SnapshotMode::None).is_ok());
        assert!(ensure_mode_supported(SnapshotMode::Turbo).is_ok());
        for (mode, needle) in [
            (SnapshotMode::Criu, "no CRIU checkpoint is ever captured or restored"),
            (SnapshotMode::Vm, "no guest execution and no restore handshake"),
        ] {
            let err = ensure_mode_supported(mode).unwrap_err().to_string();
            assert!(err.contains(needle), "{err}");
            assert!(err.contains("--snapshot-mode turbo"), "{err}");
            let backend = backend_for_mode(mode);
            let mut cfg = sample_worker_config();
            assert!(backend.prepare_worker_config(&mut cfg, Some(10), None).is_err());
            let cmd = SnapshotCommandSpec {
                program: "java".to_string(),
                args: vec!["-version".to_string()],
                env: Vec::new(),
                cwd: None,
            };
            let run_cfg = SnapshotRunConfig {
                mode,
                ..Default::default()
            };
            let err = backend
                .prepare_command(&cmd, Path::new("."), &run_cfg, Path::new("."))
                .unwrap_err()
                .to_string();
            assert!(err.contains("not implemented"), "{err}");
            let temp = tempdir().unwrap();
            assert!(backend
                .capture_checkpoint(&SnapshotCaptureRequest {
                    pid: Some(1),
                    step: 1,
                    checkpoint_dir: temp.path().join("cp"),
                    vm_name: None,
                })
                .is_err());
            assert!(!temp.path().join("cp").exists());
        }
    }

    #[test]
    fn snapshot_doctor_linux_and_macos_recommendations() {
        let tc_dir = tempdir().unwrap();
        let criu_line = |rep: &SnapshotDoctorReport| {
            rep.diagnostics
                .iter()
                .find(|d| d.starts_with("snapshot mode criu:"))
                .cloned()
                .unwrap()
        };
        let vm_line = |rep: &SnapshotDoctorReport| {
            rep.diagnostics
                .iter()
                .find(|d| d.starts_with("snapshot mode vm:"))
                .cloned()
                .unwrap()
        };

        // 1. macOS with nothing installed -> turbo; Lima + Linux JDK hints for --vm-offline only.
        let mac_empty = MockProber::empty().with_cow_fs(true);
        let rep_empty =
            probe_snapshot_capabilities_with(&mac_empty, "macos", JdkArch::Arm64, None, tc_dir.path());
        assert!(!rep_empty.proprietary_runtimes_required);
        assert_eq!(rep_empty.recommended_snapshot_mode, SnapshotMode::Turbo);
        assert!(rep_empty.next_commands.contains(&"brew install lima".to_string()));
        assert!(!rep_empty.next_commands.iter().any(|c| c.contains("vfkit")));
        assert!(rep_empty
            .next_commands
            .contains(&"rewind jdk-fetch --vendor zulu-crac --version 21 --os linux --arch arm64".to_string()));
        assert!(criu_line(&rep_empty).contains("detected tools: none; mode not implemented in this build"));

        // 2. macOS with Lima + vfkit + cached Linux ZuluCrac: still turbo (criu/vm are refused),
        //    and the report names the detected tools without implying readiness.
        create_mock_cached_jdk(tc_dir.path(), JdkVendor::ZuluCrac, 21, JdkOs::Linux, JdkArch::Arm64);
        let mac_lima = MockProber::empty()
            .with_tool("limactl", "1.0.0")
            .with_tool("vfkit", "0.6.0")
            .with_lima_instances(vec!["rewind-criu"])
            .with_cow_fs(true);
        let rep_lima =
            probe_snapshot_capabilities_with(&mac_lima, "macos", JdkArch::Arm64, None, tc_dir.path());
        assert_eq!(rep_lima.recommended_snapshot_mode, SnapshotMode::Turbo);
        assert_eq!(rep_lima.selected_macos_vm_runtime, Some(MacosVmRuntime::Lima));
        assert!(rep_lima.linux_jdk_ready);
        assert!(rep_lima.next_commands.is_empty());
        let criu = criu_line(&rep_lima);
        assert!(criu.contains("detected tools: limactl, vfkit; mode not implemented in this build"), "{criu}");
        let vm = vm_line(&rep_lima);
        assert!(vm.contains("detected tools: vfkit, limactl; mode not implemented in this build"), "{vm}");

        // 3. Linux with CRIU / Firecracker available -> turbo, no install hints for refused modes.
        for (tool, version) in [("criu", "Version: 3.19"), ("firecracker", "1.9.0")] {
            let prober = MockProber::empty().with_tool(tool, version).with_cow_fs(true);
            let rep = probe_snapshot_capabilities_with(&prober, "linux", JdkArch::X64, None, tc_dir.path());
            assert_eq!(rep.recommended_snapshot_mode, SnapshotMode::Turbo);
            assert!(rep.next_commands.is_empty(), "{:?}", rep.next_commands);
            assert!(rep.diagnostics.iter().any(|d| d.contains(&format!("detected tools: {tool};"))));
            assert!(rep.diagnostics.iter().all(|d| !d.contains("recommending")));
        }

        // 4. Linux with nothing -> turbo, nothing to install.
        let rep_linux_none =
            probe_snapshot_capabilities_with(&MockProber::empty(), "linux", JdkArch::X64, None, tc_dir.path());
        assert_eq!(rep_linux_none.recommended_snapshot_mode, SnapshotMode::Turbo);
        assert!(rep_linux_none.next_commands.is_empty());
    }

    #[test]
    fn probe_host_cow_fs_falls_back_to_temp_dir_when_parent_unwritable_or_nonexistent() {
        let temp_dir = std::env::temp_dir();
        let temp_expected = probe_host_cow_fs(&temp_dir);

        // Nonexistent relative path has no existing ancestor -> falls back to temp_dir.
        let nonexistent_rel = Path::new("nonexistent-rewind-cow-probe-parent/toolchains");
        assert_eq!(existing_ancestor(nonexistent_rel), None);
        assert_eq!(probe_host_cow_fs(nonexistent_rel), temp_expected);

        // Nonexistent path under `/` whose existing ancestor (`/`) is unwritable -> falls back.
        let nonexistent_abs = Path::new("/nonexistent-rewind-cow-probe-parent/toolchains");
        assert_eq!(probe_host_cow_fs(nonexistent_abs), temp_expected);

        // Existing unwritable parent (e.g., read-only $HOME in a sandbox) -> falls back.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let dir = tempdir().unwrap();
            let readonly_home = dir.path().join("readonly-home");
            fs::create_dir_all(&readonly_home).unwrap();
            fs::set_permissions(&readonly_home, fs::Permissions::from_mode(0o555)).unwrap();

            // Guard against root environments where 0o555 remains writable.
            let is_unwritable = match fs::create_dir(readonly_home.join("write-check")) {
                Ok(()) => {
                    let _ = fs::remove_dir(readonly_home.join("write-check"));
                    false
                }
                Err(_) => true,
            };
            if is_unwritable {
                assert_eq!(probe_host_cow_fs_in_parent(&readonly_home), None);
            }
            assert_eq!(
                probe_host_cow_fs(&readonly_home.join(".rewind/toolchains")),
                temp_expected
            );

            fs::set_permissions(&readonly_home, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[test]
    fn criu_and_vm_backends_support_python_without_cached_jdk() {
        assert!(is_python_program("python"));
        assert!(is_python_program("python3"));
        assert!(is_python_program("Python3.12"));
        assert!(is_python_program("python2.7"));
        assert!(is_python_program("/Users/dev/project/.venv/bin/python"));
        assert!(!is_python_program("java"));
        assert!(!is_python_program("python3-config"));

        let empty_tc_dir = tempdir().unwrap();
        let host_ws = Path::new("/Users/dev/project");
        let py_cmd = SnapshotCommandSpec {
            program: "/Users/dev/project/.venv/bin/python".to_string(),
            args: vec!["-m".to_string(), "rewindpy.worker".to_string()],
            env: vec![
                ("PYTHONHASHSEED".to_string(), "1167460305".to_string()),
                (
                    "PYTHONPATH".to_string(),
                    "/Users/dev/project:/Users/dev/project/python/src".to_string(),
                ),
                (
                    "VIRTUAL_ENV".to_string(),
                    "/Users/dev/project/.venv".to_string(),
                ),
                (
                    "PATH".to_string(),
                    "/Users/dev/project/.venv/bin:/Users/dev/project/tools:/usr/local/bin:/usr/bin"
                        .to_string(),
                ),
            ],
            cwd: Some(host_ws.to_path_buf()),
        };
        assert!(is_python_command(&py_cmd));

        let criu_cfg = SnapshotRunConfig {
            mode: SnapshotMode::Criu,
            criu_vm: Some("py-criu-vm".to_string()),
            ..Default::default()
        };

        // 1. macOS CRIU bridge for Python works with zero cached JDKs.
        let mac_lima_prober = MockProber::empty()
            .with_tool("limactl", "limactl version 1.0.0")
            .with_lima_instances(vec!["py-criu-vm"]);
        let mac_criu = CriuSnapshotBackend
            .build_guest_bridge_command_with(
                &py_cmd,
                host_ws,
                &criu_cfg,
                empty_tc_dir.path(),
                &mac_lima_prober,
                "macos",
                JdkArch::Arm64,
            )
            .unwrap();
        assert_eq!(mac_criu.program, "limactl");
        assert!(mac_criu.args.contains(&"py-criu-vm".to_string()));
        assert!(mac_criu.args.contains(&"python3".to_string()));
        assert!(mac_criu.args.contains(&"rewindpy.worker".to_string()));
        assert!(
            !mac_criu.args.iter().any(|a| a.starts_with("JAVA_HOME=")),
            "Python VM bridge command must not inject JAVA_HOME: {:?}",
            mac_criu.args
        );
        assert!(
            !mac_criu.args.iter().any(|a| a.starts_with("VIRTUAL_ENV=")),
            "Python VM bridge command must skip host VIRTUAL_ENV: {:?}",
            mac_criu.args
        );
        assert!(
            mac_criu
                .args
                .contains(&"PYTHONPATH=/workspace:/workspace/python/src".to_string()),
            "PYTHONPATH should remap host workspace to /workspace: {:?}",
            mac_criu.args
        );
        assert!(
            mac_criu
                .args
                .contains(&"PATH=/workspace/tools:/usr/local/bin:/usr/bin".to_string()),
            "PATH should strip host VIRTUAL_ENV/bin and preserve/remap other entries: {:?}",
            mac_criu.args
        );
        assert!(mac_criu
            .env
            .contains(&("REWIND_VM_RUNTIME".to_string(), "lima".to_string())));
        assert!(mac_criu
            .env
            .contains(&("REWIND_CRIU_VM".to_string(), "py-criu-vm".to_string())));

        // Verify REWIND_VM_PYTHON override when provided.
        let mut py_cmd_override = py_cmd.clone();
        py_cmd_override.env.push((
            "REWIND_VM_PYTHON".to_string(),
            "/opt/py312/bin/python3.12".to_string(),
        ));
        let mac_criu_override = CriuSnapshotBackend
            .build_guest_bridge_command_with(
                &py_cmd_override,
                host_ws,
                &criu_cfg,
                empty_tc_dir.path(),
                &mac_lima_prober,
                "macos",
                JdkArch::Arm64,
            )
            .unwrap();
        assert!(mac_criu_override
            .args
            .contains(&"/opt/py312/bin/python3.12".to_string()));

        // 2. Linux CRIU for Python works with zero cached JDKs.
        let linux_criu_prober = MockProber::empty().with_tool("criu", "Version: 3.19");
        let linux_criu = CriuSnapshotBackend
            .build_guest_bridge_command_with(
                &py_cmd,
                host_ws,
                &criu_cfg,
                empty_tc_dir.path(),
                &linux_criu_prober,
                "linux",
                JdkArch::X64,
            )
            .unwrap();
        assert_eq!(linux_criu, py_cmd);

        // 3. VM mode refuses for Python too, even with vfkit / firecracker on the host: it used to
        //    only add REWIND_VM_HYPERVISOR to the host command and write descriptor JSON.
        let vm_cfg = SnapshotRunConfig {
            mode: SnapshotMode::Vm,
            ..Default::default()
        };
        let mac_vfkit_prober = MockProber::empty()
            .with_tool("vfkit", "0.6.0")
            .with_cow_fs(true);
        let linux_fc_prober = MockProber::empty()
            .with_tool("firecracker", "firecracker v1.9.0")
            .with_cow_fs(true);
        for (prober, os, arch) in [
            (&mac_vfkit_prober, "macos", JdkArch::Arm64),
            (&linux_fc_prober, "linux", JdkArch::X64),
        ] {
            let err = VmSnapshotBackend
                .prepare_command_with(&py_cmd, host_ws, &vm_cfg, empty_tc_dir.path(), prober, os, arch)
                .unwrap_err()
                .to_string();
            assert!(err.contains("--snapshot-mode vm is not implemented"), "{err}");
        }
        let dir = tempdir().unwrap();
        let cp_dir = dir.path().join("py-vm-cp");
        let err = VmSnapshotBackend
            .capture_checkpoint_with(
                &SnapshotCaptureRequest {
                    pid: None,
                    step: 120,
                    checkpoint_dir: cp_dir.clone(),
                    vm_name: Some("py-vm".to_string()),
                },
                &mac_vfkit_prober,
                "macos",
                JdkArch::Arm64,
                empty_tc_dir.path(),
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("not implemented"), "{err}");
        assert!(!cp_dir.join("vm-checkpoint.json").exists());
    }

    struct CountingProber {
        inner: MockProber,
        tool_calls: std::sync::atomic::AtomicUsize,
        lima_calls: std::sync::atomic::AtomicUsize,
        cow_calls: std::sync::atomic::AtomicUsize,
    }

    impl CountingProber {
        fn new(inner: MockProber) -> Self {
            Self {
                inner,
                tool_calls: std::sync::atomic::AtomicUsize::new(0),
                lima_calls: std::sync::atomic::AtomicUsize::new(0),
                cow_calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn counts(&self) -> (usize, usize, usize) {
            (
                self.tool_calls.load(Ordering::Relaxed),
                self.lima_calls.load(Ordering::Relaxed),
                self.cow_calls.load(Ordering::Relaxed),
            )
        }
    }

    impl CapabilityProber for CountingProber {
        fn probe_tool(&self, binary: &str) -> ToolProbeStatus {
            self.tool_calls.fetch_add(1, Ordering::Relaxed);
            self.inner.probe_tool(binary)
        }

        fn list_lima_instances(&self) -> Vec<String> {
            self.lima_calls.fetch_add(1, Ordering::Relaxed);
            self.inner.list_lima_instances()
        }

        fn probe_cow_fs(&self, path: &Path) -> bool {
            self.cow_calls.fetch_add(1, Ordering::Relaxed);
            self.inner.probe_cow_fs(path)
        }
    }

    #[test]
    fn cached_capability_prober_memoizes_tools_lima_and_cow_probes() {
        let tc_dir = tempdir().unwrap();
        let ws = tempdir().unwrap();
        create_mock_cached_jdk(
            tc_dir.path(),
            JdkVendor::ZuluCrac,
            21,
            JdkOs::Linux,
            JdkArch::Arm64,
        );
        let counting = CountingProber::new(
            MockProber::empty()
                .with_tool("limactl", "1.0.0")
                .with_lima_instances(vec!["rewind-criu"])
                .with_cow_fs(true),
        );
        let cached = CachedCapabilityProber::new(counting);

        let mut first_report = None;
        for _ in 0..5 {
            let report = probe_snapshot_capabilities_with(
                &cached,
                "macos",
                JdkArch::Arm64,
                None,
                tc_dir.path(),
            );
            if let Some(prev) = &first_report {
                assert_eq!(&report, prev);
            } else {
                first_report = Some(report);
            }
        }

        let cmd = SnapshotCommandSpec {
            program: "java".to_string(),
            args: vec!["-version".to_string()],
            env: Vec::new(),
            cwd: Some(ws.path().to_path_buf()),
        };
        let cfg = SnapshotRunConfig {
            mode: SnapshotMode::Criu,
            ..Default::default()
        };
        for _ in 0..3 {
            let bridged = CriuSnapshotBackend
                .build_guest_bridge_command_with(
                    &cmd,
                    ws.path(),
                    &cfg,
                    tc_dir.path(),
                    &cached,
                    "macos",
                    JdkArch::Arm64,
                )
                .unwrap();
            assert_eq!(bridged.program, "limactl");
        }

        // Probing a non-existent child under tc_dir resolves to the same existing ancestor.
        assert!(cached.probe_cow_fs(&tc_dir.path().join("nested-nonexistent")));
        assert_eq!(cached.inner().counts(), (6, 1, 1));

        cached.clear();
        let _ = probe_snapshot_capabilities_with(
            &cached,
            "macos",
            JdkArch::Arm64,
            None,
            tc_dir.path(),
        );
        assert_eq!(cached.inner().counts(), (12, 2, 2));
    }

    #[test]
    fn snapshot_capability_cache_memoizes_reports_by_key_and_invalidates_on_clear() {
        let tc_dir = tempdir().unwrap();
        let prober = CountingProber::new(
            MockProber::empty()
                .with_tool("limactl", "1.0.0")
                .with_lima_instances(vec!["rewind-criu"])
                .with_cow_fs(true),
        );
        let cache = SnapshotCapabilityCache::new();
        assert!(cache.is_empty());

        let rep1 = cache.get_or_probe_with(&prober, "macos", JdkArch::Arm64, None, tc_dir.path());
        let rep2 = cache.get_or_probe_with(&prober, "macos", JdkArch::Arm64, None, tc_dir.path());
        let rep3 = cache.get_or_probe_with(&prober, "Darwin", JdkArch::Arm64, Some("  "), tc_dir.path());
        let rep4 = cache.get_or_probe_with(&prober, " mac ", JdkArch::Arm64, None, tc_dir.path());

        assert_eq!(rep1, rep2);
        assert_eq!(rep1, rep3);
        assert_eq!(rep1, rep4);
        assert_eq!(prober.counts(), (6, 1, 1));
        assert_eq!(cache.len(), 1);
        assert!(!cache.is_empty());

        let other_vm_rep = cache.get_or_probe_with(
            &prober,
            "macos",
            JdkArch::Arm64,
            Some("other-vm"),
            tc_dir.path(),
        );
        assert_eq!(other_vm_rep.selected_criu_vm.as_deref(), Some("other-vm"));
        assert_eq!(prober.counts(), (12, 2, 2));
        assert_eq!(cache.len(), 2);

        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.len(), 0);

        let _ = cache.get_or_probe_with(&prober, "macos", JdkArch::Arm64, None, tc_dir.path());
        assert_eq!(prober.counts(), (18, 3, 3));
        assert_eq!(cache.len(), 1);
    }
}
