use anyhow::{Context, Result};
use rewind_core::prng::SplitMix64;
use rewind_core::runner::{RunMode, RunRequest, WorkerAdapter, WorkerCommand};
use rewind_core::schema::{RunStatus, WorkerResult, DEFAULT_LOCALE, DEFAULT_TIMEZONE};
use rewind_core::snapshot::SnapshotMode;
use std::env;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub const PROBE_OUTCOME_MAGIC: [u8; 8] = *b"RWPO0001";
pub const PROBE_OUTCOME_SIZE: usize = 96;
pub const PROBE_OUTCOME_FILENAME: &str = ".probe_outcome.bin";
pub const PROBE_FLAG_TARGET_REACHED: u32 = 1 << 0;
pub const PROBE_FLAG_REPLAYABLE: u32 = 1 << 1;
pub const PROBE_FLAG_VALID_COMPLETION: u32 = 1 << 2;
pub const PROBE_FLAG_HAS_DECIDING_STEP: u32 = 1 << 3;
pub const PROBE_FLAG_PASS_FAST: u32 = 1 << 4;
pub const PROBE_FLAG_HAD_UNMANAGED: u32 = 1 << 5;
pub const PROBE_FLAG_TARGET_REACHED_KNOWN: u32 = 1 << 6;
pub const PROBE_FLAG_TARGET_REACHED_VALUE: u32 = PROBE_FLAG_TARGET_REACHED;
pub const PROBE_FLAG_HAS_JSON_FALLBACK: u32 = 1 << 7;
pub const PROBE_FLAG_HAD_EXTERNAL_IO: u32 = 1 << 8;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProbeOutcome {
    pub status: RunStatus,
    pub exit_code: i32,
    pub steps: u64,
    pub virtual_time_ns: u64,
    pub event_count: u64,
    pub flags: u32,
    pub event_hash: [u8; 32],
    pub deciding_step: i64,
}

fn status_to_u32(status: RunStatus) -> u32 {
    match status {
        RunStatus::Pass => 0,
        RunStatus::Fail => 1,
        RunStatus::Timeout => 2,
        RunStatus::Deadlock => 3,
        RunStatus::Divergence => 4,
        RunStatus::UnmanagedError => 5,
        RunStatus::HarnessError => 6,
        RunStatus::Error => 7,
    }
}

fn u32_to_status(code: u32) -> Result<RunStatus> {
    match code {
        0 => Ok(RunStatus::Pass),
        1 => Ok(RunStatus::Fail),
        2 => Ok(RunStatus::Timeout),
        3 => Ok(RunStatus::Deadlock),
        4 => Ok(RunStatus::Divergence),
        5 => Ok(RunStatus::UnmanagedError),
        6 => Ok(RunStatus::HarnessError),
        7 => Ok(RunStatus::Error),
        _ => anyhow::bail!("invalid probe outcome status code: {code}"),
    }
}

fn parse_event_hash_bytes(raw: Option<&str>) -> [u8; 32] {
    let mut out = [0u8; 32];
    let Some(s) = raw else {
        return out;
    };
    let hex = s.strip_prefix("sha256:").unwrap_or(s).trim();
    if hex.len() != 64 {
        return out;
    }
    for (i, chunk) in hex.as_bytes().chunks_exact(2).enumerate() {
        let hi = (chunk[0] as char).to_digit(16);
        let lo = (chunk[1] as char).to_digit(16);
        match (hi, lo) {
            (Some(h), Some(l)) => out[i] = ((h << 4) | l) as u8,
            _ => return [0u8; 32],
        }
    }
    out
}

impl ProbeOutcome {
    pub fn to_bytes(&self) -> [u8; PROBE_OUTCOME_SIZE] {
        let mut buf = [0u8; PROBE_OUTCOME_SIZE];
        buf[0..8].copy_from_slice(&PROBE_OUTCOME_MAGIC);
        buf[8..12].copy_from_slice(&status_to_u32(self.status).to_le_bytes());
        buf[12..16].copy_from_slice(&self.exit_code.to_le_bytes());
        buf[16..24].copy_from_slice(&self.steps.to_le_bytes());
        buf[24..32].copy_from_slice(&self.virtual_time_ns.to_le_bytes());
        buf[32..40].copy_from_slice(&self.event_count.to_le_bytes());
        buf[40..44].copy_from_slice(&self.flags.to_le_bytes());
        // 44..48: 4 zero pad bytes
        buf[48..80].copy_from_slice(&self.event_hash);
        buf[80..88].copy_from_slice(&self.deciding_step.to_le_bytes());
        // 88..96: 8 zero reserved bytes
        buf
    }

    pub fn from_bytes(buf: &[u8]) -> Result<Self> {
        if buf.len() < PROBE_OUTCOME_SIZE {
            anyhow::bail!(
                "probe outcome buffer too short: {} < {PROBE_OUTCOME_SIZE}",
                buf.len()
            );
        }
        if buf[0..8] != PROBE_OUTCOME_MAGIC {
            anyhow::bail!("invalid probe outcome magic");
        }
        let status = u32_to_status(u32::from_le_bytes(buf[8..12].try_into().unwrap()))?;
        let exit_code = i32::from_le_bytes(buf[12..16].try_into().unwrap());
        let steps = u64::from_le_bytes(buf[16..24].try_into().unwrap());
        let virtual_time_ns = u64::from_le_bytes(buf[24..32].try_into().unwrap());
        let event_count = u64::from_le_bytes(buf[32..40].try_into().unwrap());
        let flags = u32::from_le_bytes(buf[40..44].try_into().unwrap());
        let mut event_hash = [0u8; 32];
        event_hash.copy_from_slice(&buf[48..80]);
        let deciding_step = i64::from_le_bytes(buf[80..88].try_into().unwrap());
        Ok(Self {
            status,
            exit_code,
            steps,
            virtual_time_ns,
            event_count,
            flags,
            event_hash,
            deciding_step,
        })
    }

    pub fn event_hash_string(&self) -> String {
        let mut out = String::with_capacity(7 + 64);
        out.push_str("sha256:");
        for byte in self.event_hash {
            let _ = write!(out, "{byte:02x}");
        }
        out
    }

    pub fn from_worker_result(
        res: &WorkerResult,
        deciding_step: i64,
        has_json_fallback: bool,
    ) -> Self {
        let mut flags = 0u32;
        if res.is_replayable() {
            flags |= PROBE_FLAG_REPLAYABLE;
        }
        if res.valid_completion == Some(true) {
            flags |= PROBE_FLAG_VALID_COMPLETION;
        }
        if deciding_step >= 0 {
            flags |= PROBE_FLAG_HAS_DECIDING_STEP;
        }
        if res.had_unmanaged {
            flags |= PROBE_FLAG_HAD_UNMANAGED;
        }
        if let Some(tr) = res.target_reached {
            flags |= PROBE_FLAG_TARGET_REACHED_KNOWN;
            if tr {
                flags |= PROBE_FLAG_TARGET_REACHED;
            }
        }
        if has_json_fallback {
            flags |= PROBE_FLAG_HAS_JSON_FALLBACK;
        }
        if res.had_external_io {
            flags |= PROBE_FLAG_HAD_EXTERNAL_IO;
        }
        Self {
            status: res.status,
            exit_code: res.exit_code,
            steps: res.steps,
            virtual_time_ns: res.virtual_time_ns,
            event_count: res.event_count.unwrap_or(0),
            flags,
            event_hash: parse_event_hash_bytes(res.event_hash.as_deref()),
            deciding_step,
        }
    }

    pub fn to_worker_result(&self) -> WorkerResult {
        let target_reached = if (self.flags & PROBE_FLAG_TARGET_REACHED_KNOWN) != 0 {
            Some((self.flags & PROBE_FLAG_TARGET_REACHED) != 0)
        } else if (self.flags & PROBE_FLAG_TARGET_REACHED) != 0 {
            Some(true)
        } else {
            None
        };
        let valid_completion = if (self.flags & PROBE_FLAG_VALID_COMPLETION) != 0 {
            Some(true)
        } else {
            None
        };
        WorkerResult {
            status: self.status,
            exit_code: self.exit_code,
            steps: self.steps,
            virtual_time_ns: self.virtual_time_ns,
            event_count: Some(self.event_count),
            event_hash: Some(self.event_hash_string()),
            failure: None,
            first_concurrent_step: None,
            last_concurrent_step: None,
            had_unmanaged: (self.flags & PROBE_FLAG_HAD_UNMANAGED) != 0,
            had_external_io: (self.flags & PROBE_FLAG_HAD_EXTERNAL_IO) != 0,
            replayable: Some((self.flags & PROBE_FLAG_REPLAYABLE) != 0),
            unmanaged_threads_observed: None,
            unmanaged_thread_names: None,
            target_reached,
            target_name: None,
            target_entry: None,
            assertion_entry: None,
            causal_boundary_reached: None,
            valid_completion,
            first_blocker: None,
            fault_telemetry: None,
            instrumentation_gaps: None,
        }
    }

    pub fn read_from_slot(path: &Path, slot_index: usize) -> Result<Self> {
        let offset = (slot_index as u64)
            .checked_mul(PROBE_OUTCOME_SIZE as u64)
            .ok_or_else(|| anyhow::anyhow!("probe outcome slot index overflow"))?;
        let mut file = File::open(path)
            .with_context(|| format!("failed to open probe outcome file {}", path.display()))?;
        file.seek(SeekFrom::Start(offset))?;
        let mut buf = [0u8; PROBE_OUTCOME_SIZE];
        file.read_exact(&mut buf)?;
        Self::from_bytes(&buf)
    }

    pub fn write_to_slot(&self, path: &Path, slot_index: usize) -> Result<()> {
        let offset = (slot_index as u64)
            .checked_mul(PROBE_OUTCOME_SIZE as u64)
            .ok_or_else(|| anyhow::anyhow!("probe outcome slot index overflow"))?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .with_context(|| format!("failed to open probe outcome file {}", path.display()))?;
        file.seek(SeekFrom::Start(offset))?;
        file.write_all(&self.to_bytes())?;
        file.flush()?;
        Ok(())
    }
}

pub fn read_probe_outcome_or_json(
    run_dir: &Path,
    slot_path: Option<&Path>,
    slot_index: usize,
) -> Result<WorkerResult> {
    let bin_path = slot_path
        .map(PathBuf::from)
        .unwrap_or_else(|| run_dir.join(PROBE_OUTCOME_FILENAME));
    let json_path = run_dir.join(".worker_result.json");

    if bin_path.is_file() {
        if let Ok(outcome) = ProbeOutcome::read_from_slot(&bin_path, slot_index) {
            if outcome.status == RunStatus::Pass {
                return Ok(outcome.to_worker_result());
            }
            if json_path.is_file() {
                let text = fs::read_to_string(&json_path)
                    .with_context(|| format!("failed to read {}", json_path.display()))?;
                let parsed: WorkerResult = serde_json::from_str(&text)
                    .with_context(|| format!("invalid {}", json_path.display()))?;
                return Ok(parsed);
            }
            return Ok(outcome.to_worker_result());
        }
    }

    let text = fs::read_to_string(&json_path)
        .with_context(|| format!("failed to read {}", json_path.display()))?;
    let parsed: WorkerResult = serde_json::from_str(&text)
        .with_context(|| format!("invalid {}", json_path.display()))?;
    Ok(parsed)
}

#[derive(Clone, Debug)]
pub struct PythonWorker {
    pub has_rewindpy: bool,
    pub python_exe: PathBuf,
    pub venv_dir: Option<PathBuf>,
    pub project_root: PathBuf,
    pub pythonpath_entries: Vec<PathBuf>,
    pub use_stacklets: bool,
    pub target_bci_set: Vec<String>,
    pub surgical: bool,
}

fn parse_env_bool(name: &str) -> Option<bool> {
    let val = env::var(name).ok()?;
    match val.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" => Some(true),
        "0" | "false" | "no" => Some(false),
        _ => None,
    }
}

fn lexical_normalize_path(path: PathBuf) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !matches!(
                    out.components().next_back(),
                    Some(Component::RootDir | Component::Prefix(_))
                ) {
                    out.push(comp);
                }
            }
            other => out.push(other),
        }
    }
    if out.as_os_str().is_empty() {
        path
    } else {
        out
    }
}

fn resolve_pythonpath_entry(project_root: &Path, entry: &Path) -> PathBuf {
    if entry.is_absolute() {
        return entry.to_path_buf();
    }
    let abs_base = if project_root.is_absolute() {
        project_root.to_path_buf()
    } else if project_root.as_os_str().is_empty() {
        env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    } else if let Ok(cwd) = env::current_dir() {
        cwd.join(project_root)
    } else {
        project_root.to_path_buf()
    };
    lexical_normalize_path(abs_base.join(entry))
}

impl PythonWorker {
    /// Deterministic `PYTHONHASHSEED` string expected for `seed`.
    pub fn expected_python_hash_seed(seed: u64) -> String {
        SplitMix64::python_hash_seed(seed).to_string()
    }

    fn resolved_pythonpath_entries(&self) -> Vec<PathBuf> {
        let mut pp: Vec<PathBuf> = Vec::new();
        let ambient_iter = env::var_os("PYTHONPATH")
            .into_iter()
            .flat_map(|os| env::split_paths(&os).collect::<Vec<_>>());
        for entry in self.pythonpath_entries.iter().cloned().chain(ambient_iter) {
            if entry.as_os_str().is_empty() {
                continue;
            }
            let resolved = resolve_pythonpath_entry(&self.project_root, &entry);
            if !pp.contains(&resolved) {
                pp.push(resolved);
            }
        }
        pp
    }

    fn build_python_env(&self, req: &RunRequest) -> Vec<(String, String)> {
        let pp = self.resolved_pythonpath_entries();
        let pythonpath = env::join_paths(pp)
            .map(|os| os.to_string_lossy().into_owned())
            .unwrap_or_default();

        let py_hash_seed = SplitMix64::python_hash_seed(req.seed).to_string();
        let tz = if req.timezone.is_empty() {
            DEFAULT_TIMEZONE
        } else {
            req.timezone.as_str()
        };
        let locale = if req.locale.is_empty() {
            DEFAULT_LOCALE
        } else {
            req.locale.as_str()
        };
        let lc_all = if locale.eq_ignore_ascii_case("ROOT") || locale == "C" {
            "C"
        } else {
            locale
        };

        let mut env_vars = vec![
            ("PYTHONHASHSEED".to_string(), py_hash_seed),
            ("PYTHONUNBUFFERED".to_string(), "1".to_string()),
            ("TZ".to_string(), tz.to_string()),
            ("LC_ALL".to_string(), lc_all.to_string()),
        ];
        if !pythonpath.is_empty() {
            env_vars.push(("PYTHONPATH".to_string(), pythonpath));
        }
        if let Some(ref venv) = self.venv_dir {
            env_vars.push((
                "VIRTUAL_ENV".to_string(),
                venv.to_string_lossy().into_owned(),
            ));
            let bin_dir = if venv.join("bin").is_dir() {
                venv.join("bin")
            } else {
                venv.join("Scripts")
            };
            if bin_dir.is_dir() {
                let mut paths = vec![bin_dir];
                if let Some(existing) = env::var_os("PATH") {
                    paths.extend(env::split_paths(&existing));
                }
                if let Ok(joined) = env::join_paths(paths) {
                    env_vars.push(("PATH".to_string(), joined.to_string_lossy().into_owned()));
                }
            }
        }
        if self.use_stacklets {
            env_vars.push(("REWIND_USE_STACKLETS".to_string(), "1".to_string()));
        }
        if !self.target_bci_set.is_empty() {
            env_vars.push((
                "REWIND_TARGET_BCI_SET".to_string(),
                self.target_bci_set.join(","),
            ));
        }
        if self.surgical {
            env_vars.push(("REWIND_STRATEGY".to_string(), "surgical".to_string()));
        }
        env_vars
    }

    fn build_module_command(&self, req: &RunRequest, module: &str) -> WorkerCommand {
        WorkerCommand {
            program: self.python_exe.to_string_lossy().into_owned(),
            args: vec!["-m".to_string(), module.to_string()],
            env: self.build_python_env(req),
            cwd: Some(self.project_root.clone()),
        }
    }

    fn is_fork_server_enabled(&self) -> bool {
        if parse_env_bool("REWIND_NO_WARM_POOL") == Some(true)
            || parse_env_bool("REWIND_FORK_SERVER") == Some(false)
            || parse_env_bool("REWIND_WARM_WORKER") == Some(false)
        {
            return false;
        }
        if parse_env_bool("REWIND_FORK_SERVER") == Some(true)
            || parse_env_bool("REWIND_WARM_WORKER") == Some(true)
        {
            return true;
        }
        cfg!(unix)
            && (self.has_rewindpy
                || self
                    .pythonpath_entries
                    .iter()
                    .map(|p| resolve_pythonpath_entry(&self.project_root, p))
                    .any(|p| p.join("rewindpy/fork_server.py").is_file()))
    }
}

fn effective_turbo_prefix_until_step(req: &RunRequest) -> Option<u64> {
    if req.snapshot.mode != SnapshotMode::Turbo {
        return None;
    }
    match &req.mode {
        RunMode::Fork { from_step, .. } => {
            let k = req
                .forced_step
                .map_or(*from_step, |fs| (*from_step).min(fs.saturating_sub(1)));
            if k > 0 && k >= req.snapshot.threshold_steps.unwrap_or(0) {
                Some(k)
            } else {
                req.snapshot.turbo_prefix_until_step.filter(|&v| v > 0)
            }
        }
        RunMode::Replay { .. } => req.snapshot.turbo_prefix_until_step.filter(|&v| v > 0),
        _ => None,
    }
}

impl WorkerAdapter for PythonWorker {
    fn build_command(
        &self,
        req: &RunRequest,
        run_dir: &Path,
        _config_path: &Path,
    ) -> Result<WorkerCommand> {
        let mut cmd = self.build_module_command(req, "rewindpy.worker");
        if let Some(k) = effective_turbo_prefix_until_step(req) {
            cmd.env
                .push(("REWIND_TURBO_PREFIX_UNTIL_STEP".to_string(), k.to_string()));
        }
        if req.pass_fast || parse_env_bool("REWIND_BINARY_IPC") == Some(true) {
            cmd.env.push((
                "REWIND_PROBE_OUTCOME_PATH".to_string(),
                run_dir
                    .join(PROBE_OUTCOME_FILENAME)
                    .to_string_lossy()
                    .into_owned(),
            ));
        }
        Ok(cmd)
    }

    fn build_server_command(&self, req: &RunRequest) -> Result<Option<WorkerCommand>> {
        if matches!(req.snapshot.mode, SnapshotMode::Criu | SnapshotMode::Vm) {
            return Ok(None);
        }
        if req.no_warm_pool || req.perturbations.scrub_env || !self.is_fork_server_enabled() {
            return Ok(None);
        }
        let mut cmd = self.build_module_command(req, "rewindpy.fork_server");
        cmd.args.extend([
            "--project-root".into(),
            self.project_root.to_string_lossy().into_owned(),
        ]);
        if !req.target.is_empty() {
            cmd.args
                .extend(["--target-hint".into(), req.target.clone()]);
        }
        if req.target_kind == "script" {
            // Script top-level code must only run in the child, with its own argv.
            cmd.args.push("--skip-target-import".into());
        }
        Ok(Some(cmd))
    }

    /// Interpreter, module, env overrides (PYTHONPATH, venv, system/user-site, TZ/LC_ALL,
    /// stacklets, surgical), active ambient execution overrides, cwd, plus digests of the rewindpy
    /// sources, any installed venv/system/user `site-packages` distributions/editable targets, and
    /// any sibling/external PYTHONPATH source/data trees or archive entries (`.zip`/`.whl`/`.egg`)
    /// the worker can import or read.
    fn launch_fingerprint(&self, req: &RunRequest) -> String {
        let cmd = self.build_module_command(req, "rewindpy.worker");
        let rewindpy = rewindpy_sources_digest_with_cap(
            self,
            rewind_core::hash::MAX_PYTHON_PROJECT_DATA_FILES,
            rewind_core::hash::MAX_PYTHON_PROJECT_DATA_BYTES,
        );
        let pythonpath_deps = pythonpath_sources_digest(self);
        let effective_venv = self
            .venv_dir
            .clone()
            .or_else(|| crate::project::infer_venv_dir_from_python(&self.python_exe));
        let pp_entries = self.resolved_pythonpath_entries();
        let site_inputs = resolve_site_package_inputs(
            &self.project_root,
            &self.python_exe,
            effective_venv.as_deref(),
            &cmd.args,
            &cmd.env,
            req.perturbations.scrub_env,
            &req.runtime_version,
        );
        let venv_deps = rewind_core::hash::hash_python_site_packages_digest(
            effective_venv.as_deref(),
            &site_inputs.extra_site_dirs,
            Some(&self.project_root),
            &pp_entries,
        );
        let script_dir_deps = script_import_dir_digest_with_cap(
            self,
            req,
            rewind_core::hash::MAX_PYTHON_PROJECT_DATA_FILES,
            rewind_core::hash::MAX_PYTHON_PROJECT_DATA_BYTES,
        );
        let ambient: Vec<String> = rewind_core::runner::ambient_execution_override_entries(req)
            .into_iter()
            .map(|(k, v)| format!("ambient:{k}={v}"))
            .collect();
        let mut extra: Vec<&str> = Vec::with_capacity(8 + ambient.len());
        extra.push("python");
        extra.push(if self.has_rewindpy { "has" } else { "no" });
        extra.push(if site_inputs.user_site_enabled {
            "usersite:on"
        } else {
            "usersite:off"
        });
        extra.push(if site_inputs.sys_site_enabled {
            "syssite:on"
        } else {
            "syssite:off"
        });
        extra.push(rewindpy.digest.as_str());
        extra.push(pythonpath_deps.digest.as_str());
        extra.push(venv_deps.digest.as_str());
        if !script_dir_deps.digest.is_empty() {
            extra.push(script_dir_deps.digest.as_str());
        }
        for entry in &ambient {
            extra.push(entry.as_str());
        }
        let fp = rewind_core::runner::worker_command_fingerprint(&cmd, &extra);
        if rewindpy.uncacheable
            || pythonpath_deps.uncacheable
            || venv_deps.uncacheable
            || site_inputs.uncacheable
            || script_dir_deps.uncacheable
        {
            format!("{}{fp}", rewind_core::hash::UNCACHEABLE_INPUTS_HASH_PREFIX)
        } else {
            fp
        }
    }
}

fn python_args_have_any_short_flag(args: &[String], targets: &[char]) -> bool {
    for arg in args {
        if arg == "--" || arg == "-m" || arg == "-c" || arg == "-" || !arg.starts_with('-') {
            break;
        }
        if !arg.starts_with("--") && !arg.contains('=') {
            for ch in arg[1..].chars() {
                if matches!(ch, 'W' | 'X' | 'c' | 'm' | 'Q') {
                    break;
                }
                if targets.contains(&ch) {
                    return true;
                }
            }
        }
    }
    false
}

fn python_args_disable_user_site(args: &[String]) -> bool {
    python_args_have_any_short_flag(args, &['s', 'I', 'S'])
}

fn python_args_disable_site(args: &[String]) -> bool {
    python_args_have_any_short_flag(args, &['S'])
}

fn python_args_ignore_env(args: &[String]) -> bool {
    python_args_have_any_short_flag(args, &['E', 'I'])
}

fn effective_python_env_var(
    cmd_env: &[(String, String)],
    scrub_env: bool,
    key: &str,
) -> Option<String> {
    if let Some((_, v)) = cmd_env.iter().rev().find(|(k, _)| k == key) {
        return Some(v.clone());
    }
    if scrub_env {
        return None;
    }
    env::var_os(key).map(|v| v.to_string_lossy().into_owned())
}

fn python_no_usersite_active(cmd_env: &[(String, String)], scrub_env: bool) -> bool {
    effective_python_env_var(cmd_env, scrub_env, "PYTHONNOUSERSITE")
        .is_some_and(|v| !v.is_empty() && v != "0")
}

fn push_unique_path(out: &mut Vec<PathBuf>, path: PathBuf) {
    if !out.contains(&path) {
        out.push(path);
    }
}

fn is_bin_dir_name(name: &OsStr) -> bool {
    name.to_str()
        .is_some_and(|s| s == "bin" || s.eq_ignore_ascii_case("scripts"))
}

fn push_prefixes_from_exe_path(exe: &Path, out: &mut Vec<PathBuf>) {
    let mut add_for = |p: &Path| {
        if let Some(parent) = p.parent().filter(|d| !d.as_os_str().is_empty()) {
            if parent.file_name().is_some_and(is_bin_dir_name) {
                if let Some(prefix) = parent.parent().filter(|d| !d.as_os_str().is_empty()) {
                    push_unique_path(out, prefix.to_path_buf());
                }
            } else {
                push_unique_path(out, parent.to_path_buf());
            }
        }
    };
    add_for(exe);
    if let Ok(canon) = fs::canonicalize(exe) {
        if canon != exe {
            add_for(&canon);
        }
    }
}

fn push_prefixes_from_home_dir(home_dir: &Path, out: &mut Vec<PathBuf>) {
    let mut add_for = |dir: &Path| {
        if dir.file_name().is_some_and(is_bin_dir_name) {
            if let Some(prefix) = dir.parent().filter(|d| !d.as_os_str().is_empty()) {
                push_unique_path(out, prefix.to_path_buf());
            }
        } else if !dir.as_os_str().is_empty() {
            push_unique_path(out, dir.to_path_buf());
        }
    };
    add_for(home_dir);
    if let Ok(canon) = fs::canonicalize(home_dir) {
        if canon != home_dir {
            add_for(&canon);
        }
    }
}

fn resolve_python_exe_for_prefix(
    project_root: &Path,
    python_exe: &Path,
    cmd_env: &[(String, String)],
) -> Option<PathBuf> {
    if python_exe.as_os_str().is_empty() {
        return None;
    }
    if python_exe.components().count() == 1 {
        // `PATH` is preserved even under `--scrub-env`.
        let path_var = effective_python_env_var(cmd_env, false, "PATH")?;
        for dir in env::split_paths(&path_var) {
            let cand = dir.join(python_exe);
            if cand.is_file() {
                return Some(cand);
            }
        }
        return None;
    }
    if python_exe.is_relative() {
        Some(resolve_pythonpath_entry(project_root, python_exe))
    } else {
        Some(python_exe.to_path_buf())
    }
}

#[derive(Default)]
struct VenvSiteConfig {
    include_system_site_packages: bool,
    user_site_allowed: bool,
    base_prefixes: Vec<PathBuf>,
    base_executables: Vec<PathBuf>,
    uncacheable: bool,
}

fn parse_venv_site_config(venv: &Path) -> VenvSiteConfig {
    let cfg_path = venv.join("pyvenv.cfg");
    match fs::symlink_metadata(&cfg_path) {
        Ok(_) => match fs::read_to_string(&cfg_path) {
            Ok(text) => {
                let mut cfg = VenvSiteConfig::default();
                let resolve_cfg_path = |raw: &str| -> Option<PathBuf> {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        return None;
                    }
                    let p = Path::new(trimmed);
                    Some(if p.is_relative() {
                        lexical_normalize_path(venv.join(p))
                    } else {
                        p.to_path_buf()
                    })
                };
                for line in text.lines() {
                    let trimmed_line = line.trim();
                    if trimmed_line.is_empty() || trimmed_line.starts_with('#') {
                        continue;
                    }
                    let Some((k, v)) = trimmed_line.split_once('=') else {
                        continue;
                    };
                    let key = k.trim();
                    if key.eq_ignore_ascii_case("include-system-site-packages") {
                        cfg.include_system_site_packages = v.trim().eq_ignore_ascii_case("true");
                    } else if key.eq_ignore_ascii_case("base-prefix")
                        || key.eq_ignore_ascii_case("base-exec-prefix")
                    {
                        if let Some(p) = resolve_cfg_path(v) {
                            push_unique_path(&mut cfg.base_prefixes, p);
                        }
                    } else if key.eq_ignore_ascii_case("home") {
                        if let Some(home_dir) = resolve_cfg_path(v) {
                            push_prefixes_from_home_dir(&home_dir, &mut cfg.base_prefixes);
                        }
                    } else if key.eq_ignore_ascii_case("base-executable") {
                        if let Some(exe) = resolve_cfg_path(v) {
                            push_unique_path(&mut cfg.base_executables, exe);
                        }
                    }
                }
                cfg.user_site_allowed = cfg.include_system_site_packages;
                cfg
            }
            Err(_) => VenvSiteConfig {
                uncacheable: true,
                ..VenvSiteConfig::default()
            },
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => VenvSiteConfig {
            user_site_allowed: venv.join("conda-meta").is_dir(),
            ..VenvSiteConfig::default()
        },
        Err(_) => VenvSiteConfig {
            uncacheable: true,
            ..VenvSiteConfig::default()
        },
    }
}

fn parse_python_major_minor(version: &str) -> Option<(u32, u32)> {
    let trimmed = version.trim().trim_matches('"');
    let mut parts = trimmed.split('.');
    let maj: u32 = parts.next()?.parse().ok()?;
    let min_raw = parts.next()?;
    let min_digits: String = min_raw
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    let min: u32 = min_digits.parse().ok()?;
    Some((maj, min))
}

fn check_dir_readable_or_absent(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(lmeta) if lmeta.file_type().is_symlink() => {
            !fs::metadata(path).is_ok_and(|m| m.is_dir())
        }
        Ok(lmeta) if lmeta.is_dir() => false,
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => true,
    }
}

fn push_userbase_site_candidates(
    base: &Path,
    ver: Option<(u32, u32)>,
    out: &mut Vec<PathBuf>,
    uncacheable: &mut bool,
) {
    if let Some((maj, min)) = ver {
        for sub in [
            format!("lib/python{maj}.{min}/site-packages"),
            format!("lib/python{maj}.{min}/dist-packages"),
            format!("lib/python{maj}.{min}t/site-packages"),
            format!("lib/pypy{maj}.{min}/site-packages"),
        ] {
            push_unique_path(out, base.join(sub));
        }
        #[cfg(target_os = "macos")]
        push_unique_path(out, base.join("lib/python/site-packages"));
        #[cfg(windows)]
        {
            push_unique_path(out, base.join(format!("Python{maj}{min}/site-packages")));
            push_unique_path(out, base.join(format!("Python{maj}{min}t/site-packages")));
        }
        return;
    }

    #[cfg(target_os = "macos")]
    push_unique_path(out, base.join("lib/python/site-packages"));
    let lib_dir = base.join("lib");
    match fs::read_dir(&lib_dir) {
        Ok(rd) => {
            for entry in rd {
                let Ok(entry) = entry else {
                    *uncacheable = true;
                    continue;
                };
                let fname = entry.file_name();
                let fname_str = fname.to_string_lossy();
                if fname_str.starts_with("python") || fname_str.starts_with("pypy") {
                    push_unique_path(out, entry.path().join("site-packages"));
                    push_unique_path(out, entry.path().join("dist-packages"));
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => *uncacheable = true,
    }
}

fn push_system_site_candidates(
    prefix: &Path,
    ver: Option<(u32, u32)>,
    out: &mut Vec<PathBuf>,
    uncacheable: &mut bool,
) {
    if check_dir_readable_or_absent(prefix) {
        *uncacheable = true;
        return;
    }
    if let Some((maj, min)) = ver {
        for sub in [
            format!("lib/python{maj}.{min}/site-packages"),
            format!("lib/python{maj}.{min}/dist-packages"),
            format!("lib/python{maj}.{min}t/site-packages"),
            format!("lib/python{maj}.{min}t/dist-packages"),
            format!("lib/python{maj}/dist-packages"),
            format!("lib/python{maj}/site-packages"),
            format!("lib/pypy{maj}.{min}/site-packages"),
            format!("lib/pypy{maj}.{min}/dist-packages"),
            format!("lib64/python{maj}.{min}/site-packages"),
            format!("lib64/python{maj}.{min}/dist-packages"),
            format!("lib64/python{maj}.{min}t/site-packages"),
            format!("lib64/python{maj}/dist-packages"),
        ] {
            push_unique_path(out, prefix.join(sub));
        }
        push_unique_path(out, prefix.join("Lib/site-packages"));
        push_unique_path(out, prefix.join("site-packages"));
        return;
    }

    push_unique_path(out, prefix.join("Lib/site-packages"));
    push_unique_path(out, prefix.join("site-packages"));
    for lib_name in ["lib", "lib64"] {
        let lib_dir = prefix.join(lib_name);
        match fs::read_dir(&lib_dir) {
            Ok(rd) => {
                for entry in rd {
                    let Ok(entry) = entry else {
                        *uncacheable = true;
                        continue;
                    };
                    let fname = entry.file_name();
                    let fname_str = fname.to_string_lossy();
                    if fname_str.starts_with("python") || fname_str.starts_with("pypy") {
                        push_unique_path(out, entry.path().join("site-packages"));
                        push_unique_path(out, entry.path().join("dist-packages"));
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => *uncacheable = true,
        }
    }
}

struct SitePackageInputs {
    user_site_enabled: bool,
    sys_site_enabled: bool,
    extra_site_dirs: Vec<PathBuf>,
    uncacheable: bool,
}

fn resolve_site_package_inputs(
    project_root: &Path,
    python_exe: &Path,
    effective_venv: Option<&Path>,
    cmd_args: &[String],
    cmd_env: &[(String, String)],
    scrub_env: bool,
    runtime_version: &str,
) -> SitePackageInputs {
    let ignore_env = python_args_ignore_env(cmd_args);
    let disable_site = python_args_disable_site(cmd_args);
    let disable_user_site_flag = python_args_disable_user_site(cmd_args);
    let no_usersite_env = !ignore_env && python_no_usersite_active(cmd_env, scrub_env);

    let venv_cfg = if let Some(venv) = effective_venv {
        parse_venv_site_config(venv)
    } else {
        VenvSiteConfig {
            include_system_site_packages: true,
            user_site_allowed: true,
            ..VenvSiteConfig::default()
        }
    };
    let mut uncacheable = venv_cfg.uncacheable;
    let sys_site_enabled = !disable_site && venv_cfg.include_system_site_packages;
    let user_site_enabled =
        !disable_site && !disable_user_site_flag && !no_usersite_env && venv_cfg.user_site_allowed;

    if !sys_site_enabled && !user_site_enabled {
        return SitePackageInputs {
            user_site_enabled: false,
            sys_site_enabled: false,
            extra_site_dirs: Vec::new(),
            uncacheable,
        };
    }

    let ver = parse_python_major_minor(runtime_version);
    let mut candidates = Vec::new();

    if sys_site_enabled {
        let mut sys_prefixes: Vec<PathBuf> = Vec::new();
        let explicit_pyhome = if !ignore_env {
            effective_python_env_var(cmd_env, scrub_env, "PYTHONHOME")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        } else {
            None
        };
        if let Some(ref raw_home) = explicit_pyhome {
            for entry in env::split_paths(raw_home) {
                if entry.as_os_str().is_empty() {
                    continue;
                }
                let prefix = resolve_pythonpath_entry(project_root, &entry);
                uncacheable |= check_dir_readable_or_absent(&prefix);
                uncacheable |= check_dir_readable_or_absent(&prefix.join("lib"));
                push_unique_path(&mut sys_prefixes, prefix);
            }
        }

        if let Some(venv) = effective_venv {
            let venv_canon = fs::canonicalize(venv).ok();
            let mut add_non_venv_prefix = |p: PathBuf| {
                let p_canon = fs::canonicalize(&p).ok();
                let is_same_as_venv = p == venv
                    || venv_canon
                        .as_ref()
                        .zip(p_canon.as_ref())
                        .is_some_and(|(vc, pc)| vc == pc);
                if !is_same_as_venv {
                    push_unique_path(&mut sys_prefixes, p);
                }
            };
            for p in &venv_cfg.base_prefixes {
                add_non_venv_prefix(p.clone());
                if let Ok(canon) = fs::canonicalize(p) {
                    add_non_venv_prefix(canon);
                }
            }
            let mut base_exe_prefixes = Vec::new();
            for exe in &venv_cfg.base_executables {
                push_prefixes_from_exe_path(exe, &mut base_exe_prefixes);
            }
            if let Some(exe) =
                resolve_python_exe_for_prefix(project_root, python_exe, cmd_env)
            {
                if let Ok(canon_exe) = fs::canonicalize(&exe) {
                    push_prefixes_from_exe_path(&canon_exe, &mut base_exe_prefixes);
                }
            }
            for p in base_exe_prefixes {
                add_non_venv_prefix(p);
            }
        } else if explicit_pyhome.is_none() {
            if let Some(exe) =
                resolve_python_exe_for_prefix(project_root, python_exe, cmd_env)
            {
                push_prefixes_from_exe_path(&exe, &mut sys_prefixes);
            }
        }

        for prefix in &sys_prefixes {
            push_system_site_candidates(prefix, ver, &mut candidates, &mut uncacheable);
        }
    }

    if user_site_enabled {
        let explicit_userbase = if !ignore_env {
            effective_python_env_var(cmd_env, scrub_env, "PYTHONUSERBASE")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        } else {
            None
        };

        if let Some(raw_ub) = explicit_userbase {
            let ub = resolve_pythonpath_entry(project_root, Path::new(&raw_ub));
            uncacheable |= check_dir_readable_or_absent(&ub);
            uncacheable |= check_dir_readable_or_absent(&ub.join("lib"));
            push_userbase_site_candidates(&ub, ver, &mut candidates, &mut uncacheable);
        } else if !scrub_env {
            #[cfg(unix)]
            if let Some(home) = env::var_os("HOME").filter(|v| !v.is_empty()).map(PathBuf::from) {
                let local_base = home.join(".local");
                uncacheable |= check_dir_readable_or_absent(&local_base.join("lib"));
                push_userbase_site_candidates(&local_base, ver, &mut candidates, &mut uncacheable);
                #[cfg(target_os = "macos")]
                {
                    if let Some((maj, min)) = ver {
                        let fw_base = home.join("Library/Python").join(format!("{maj}.{min}"));
                        push_unique_path(&mut candidates, fw_base.join("lib/python/site-packages"));
                        push_unique_path(
                            &mut candidates,
                            fw_base.join(format!("lib/python{maj}.{min}/site-packages")),
                        );
                    } else {
                        let lib_py = home.join("Library/Python");
                        match fs::read_dir(&lib_py) {
                            Ok(rd) => {
                                for entry in rd.flatten() {
                                    let base = entry.path();
                                    if base.is_dir() {
                                        push_userbase_site_candidates(
                                            &base,
                                            None,
                                            &mut candidates,
                                            &mut uncacheable,
                                        );
                                    }
                                }
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                            Err(_) => uncacheable = true,
                        }
                    }
                }
            }

            #[cfg(windows)]
            {
                let appdata = env::var_os("APPDATA")
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
                    .or_else(|| {
                        env::var_os("USERPROFILE")
                            .or_else(|| env::var_os("HOME"))
                            .filter(|v| !v.is_empty())
                            .map(|h| PathBuf::from(h).join("AppData").join("Roaming"))
                    });
                if let Some(base_dir) = appdata {
                    let py_base = base_dir.join("Python");
                    push_userbase_site_candidates(&py_base, ver, &mut candidates, &mut uncacheable);
                }
            }
        }
    }

    SitePackageInputs {
        user_site_enabled,
        sys_site_enabled,
        extra_site_dirs: candidates,
        uncacheable,
    }
}

struct PythonpathSourcesDigest {
    digest: String,
    uncacheable: bool,
}

/// Digest source and non-ignored package data trees (under `pythonpath_entries` and ambient
/// `PYTHONPATH` outside `worker.project_root` / `venv_dir`) and file entries on `PYTHONPATH`
/// (e.g. `.zip`/`.whl`/`.egg` archives, including inside `worker.project_root`), resolving
/// relative paths against `worker.project_root`, enforcing the project data file/size cap, and
/// flagging unreadable/broken entries uncacheable.
fn pythonpath_sources_digest(worker: &PythonWorker) -> PythonpathSourcesDigest {
    pythonpath_sources_digest_with_cap(
        worker,
        rewind_core::hash::MAX_PYTHON_PROJECT_DATA_FILES,
        rewind_core::hash::MAX_PYTHON_PROJECT_DATA_BYTES,
    )
}

fn is_covered_by_venv_site_packages(venv_canon: &Path, entry_canon: &Path) -> bool {
    let Ok(rel) = entry_canon.strip_prefix(venv_canon) else {
        return false;
    };
    if rel.as_os_str().is_empty() {
        return true;
    }
    if rel
        .components()
        .any(|c| c.as_os_str() == "site-packages" || c.as_os_str() == "dist-packages")
    {
        return true;
    }
    entry_canon.join("site-packages").is_dir()
        || entry_canon.join("dist-packages").is_dir()
        || (rel.components().count() == 1
            && matches!(rel.as_os_str().to_str(), Some("lib" | "lib64" | "Lib")))
}

fn should_skip_pythonpath_dir_canon(
    proj_canon: Option<&Path>,
    venv_canon: Option<&Path>,
    entry_canon: &Path,
) -> bool {
    proj_canon.is_some_and(|p| rewind_core::hash::is_covered_by_python_dir_walk(p, entry_canon))
        || venv_canon.is_some_and(|v| is_covered_by_venv_site_packages(v, entry_canon))
}

fn pythonpath_sources_digest_with_cap(
    worker: &PythonWorker,
    max_data_files: usize,
    max_data_bytes: u64,
) -> PythonpathSourcesDigest {
    use std::collections::HashSet;

    let mut dir_roots: Vec<PathBuf> = Vec::new();
    let mut seen_roots: HashSet<PathBuf> = HashSet::new();
    let mut file_entries: Vec<(String, PathBuf)> = Vec::new();
    let mut seen_files: HashSet<PathBuf> = HashSet::new();
    let mut entry_symlinks: Vec<(String, String)> = Vec::new();
    let mut uncacheable = false;
    let proj_canon = fs::canonicalize(&worker.project_root).ok();
    let venv_canon = worker
        .venv_dir
        .as_deref()
        .and_then(|v| fs::canonicalize(v).ok());

    for resolved in worker.resolved_pythonpath_entries() {
        let lmeta = match fs::symlink_metadata(&resolved) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                uncacheable = true;
                continue;
            }
        };
        if lmeta.file_type().is_symlink() {
            let target = fs::read_link(&resolved)
                .map(|p| rewind_core::hash::encode_path_lossless(&p))
                .unwrap_or_else(|e| format!("<unreadable:{e}>"));
            let label = rewind_core::hash::encode_path_lossless(&resolved);
            match fs::metadata(&resolved) {
                Ok(rmeta) if rmeta.is_file() => {
                    entry_symlinks.push((label.clone(), format!("file:{target}")));
                    match fs::canonicalize(&resolved) {
                        Ok(canon) => {
                            if seen_files.insert(canon.clone()) {
                                file_entries.push((label, canon));
                            }
                        }
                        Err(_) => uncacheable = true,
                    }
                }
                Ok(rmeta) if rmeta.is_dir() => {
                    let Ok(canon) = fs::canonicalize(&resolved) else {
                        entry_symlinks.push((label, format!("unresolved-dir:{target}")));
                        uncacheable = true;
                        continue;
                    };
                    if should_skip_pythonpath_dir_canon(
                        proj_canon.as_deref(),
                        venv_canon.as_deref(),
                        &canon,
                    ) {
                        continue;
                    }
                    entry_symlinks.push((label, format!("dir:{target}")));
                    if seen_roots.insert(canon.clone()) {
                        dir_roots.push(canon);
                    }
                }
                Ok(_) => {
                    entry_symlinks.push((label, format!("special:{target}")));
                    uncacheable = true;
                }
                Err(_) => {
                    entry_symlinks.push((label, format!("unresolved:{target}")));
                    uncacheable = true;
                }
            }
        } else if lmeta.is_file() {
            match fs::canonicalize(&resolved) {
                Ok(canon) => {
                    if seen_files.insert(canon.clone()) {
                        file_entries
                            .push((rewind_core::hash::encode_path_lossless(&resolved), canon));
                    }
                }
                Err(_) => uncacheable = true,
            }
        } else if lmeta.is_dir() {
            let Ok(canon) = fs::canonicalize(&resolved) else {
                uncacheable = true;
                continue;
            };
            if should_skip_pythonpath_dir_canon(
                proj_canon.as_deref(),
                venv_canon.as_deref(),
                &canon,
            ) {
                continue;
            }
            if seen_roots.insert(canon.clone()) {
                dir_roots.push(canon);
            }
        } else {
            uncacheable = true;
        }
    }
    if dir_roots.is_empty() && file_entries.is_empty() && entry_symlinks.is_empty() && !uncacheable
    {
        return PythonpathSourcesDigest {
            digest: String::new(),
            uncacheable: false,
        };
    }
    dir_roots.sort_by(|a, b| {
        rewind_core::hash::encode_path_lossless(a).cmp(&rewind_core::hash::encode_path_lossless(b))
    });
    file_entries.sort_by(|a, b| a.0.cmp(&b.0));
    file_entries.dedup_by(|a, b| a.0 == b.0);
    entry_symlinks.sort();
    entry_symlinks.dedup();

    let covered_rewindpy_canon: HashSet<PathBuf> = rewindpy_package_roots(worker)
        .into_iter()
        .filter(|r| r.is_dir())
        .filter_map(|r| fs::canonicalize(&r).ok())
        .collect();

    let mut manifest: Vec<u8> = Vec::new();
    for root in dir_roots {
        let skip_top_rewindpy = fs::canonicalize(root.join("rewindpy"))
            .ok()
            .is_some_and(|rw_canon| covered_rewindpy_canon.contains(&rw_canon));
        let walked = rewind_core::hash::collect_pythonpath_tree_with_skip_top_rewindpy(
            &root,
            skip_top_rewindpy,
            max_data_files,
            max_data_bytes,
        );
        push_manifest_field(&mut manifest, b"pp-root");
        push_manifest_field(
            &mut manifest,
            rewind_core::hash::encode_path_lossless(&root).as_bytes(),
        );
        feed_walked_python_tree(&mut manifest, &walked, &mut uncacheable);
    }
    for (label, path) in file_entries {
        push_manifest_field(&mut manifest, b"pp-file");
        push_manifest_field(&mut manifest, label.as_bytes());
        if let Ok((digest, exec_bits)) = rewind_core::hash::hash_file_sha256_and_exec_bits(&path) {
            push_manifest_field(&mut manifest, &digest);
            push_manifest_field(&mut manifest, &exec_bits.to_le_bytes());
        } else {
            uncacheable = true;
            push_manifest_field(&mut manifest, b"unreadable");
        }
    }
    for (label, info) in entry_symlinks {
        push_manifest_field(&mut manifest, b"pp-symlink");
        push_manifest_field(&mut manifest, label.as_bytes());
        push_manifest_field(&mut manifest, info.as_bytes());
    }
    if uncacheable {
        push_manifest_field(&mut manifest, b"uncacheable");
    }
    PythonpathSourcesDigest {
        digest: rewind_core::hash::sha256_hex(&manifest),
        uncacheable,
    }
}

fn push_manifest_field(buf: &mut Vec<u8>, bytes: &[u8]) {
    buf.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    buf.extend_from_slice(bytes);
}

fn feed_walked_python_tree(
    manifest: &mut Vec<u8>,
    walked: &rewind_core::hash::PythonpathTreeWalk,
    uncacheable: &mut bool,
) {
    *uncacheable |= walked.uncacheable;
    for (rel, path) in &walked.files {
        push_manifest_field(manifest, b"f");
        push_manifest_field(manifest, rel.as_bytes());
        if let Ok((digest, exec_bits)) = rewind_core::hash::hash_file_sha256_and_exec_bits(path) {
            push_manifest_field(manifest, &digest);
            push_manifest_field(manifest, &exec_bits.to_le_bytes());
        } else {
            *uncacheable = true;
            push_manifest_field(manifest, b"unreadable");
        }
    }
    for dir_rel in &walked.dirs {
        push_manifest_field(manifest, b"d");
        push_manifest_field(manifest, dir_rel.as_bytes());
    }
    for (rel, info) in &walked.symlink_entries {
        push_manifest_field(manifest, b"s");
        push_manifest_field(manifest, rel.as_bytes());
        push_manifest_field(manifest, info.as_bytes());
    }
}

fn rewindpy_package_roots(worker: &PythonWorker) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = worker
        .pythonpath_entries
        .iter()
        .map(|p| resolve_pythonpath_entry(&worker.project_root, p).join("rewindpy"))
        .collect();
    if let Some(venv) = &worker.venv_dir {
        for lib in ["lib", "Lib"] {
            if let Ok(rd) = fs::read_dir(venv.join(lib)) {
                for e in rd.flatten() {
                    roots.push(e.path().join("site-packages").join("rewindpy"));
                }
            }
            roots.push(venv.join(lib).join("site-packages").join("rewindpy"));
        }
    }
    roots
}

/// Digest of every non-ignored source and package resource file under `rewindpy/` visible through
/// the worker's `PYTHONPATH` entries or venv `site-packages`, using the shared bounded tree
/// walker so edits to package data files invalidate the pass cache.
fn rewindpy_sources_digest_with_cap(
    worker: &PythonWorker,
    max_data_files: usize,
    max_data_bytes: u64,
) -> PythonpathSourcesDigest {
    let mut out = String::new();
    let mut uncacheable = false;
    for root in rewindpy_package_roots(worker) {
        let lmeta = match fs::symlink_metadata(&root) {
            Ok(m) => m,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                continue;
            }
            Err(_) => {
                uncacheable = true;
                continue;
            }
        };
        let root_key = rewind_core::hash::encode_path_lossless(&root);
        let mut symlink_info: Option<String> = None;
        if lmeta.file_type().is_symlink() {
            let target_str = fs::read_link(&root)
                .map(|p| rewind_core::hash::encode_path_lossless(&p))
                .unwrap_or_else(|e| format!("<unreadable:{e}>"));
            match fs::metadata(&root) {
                Ok(rmeta) if rmeta.is_dir() => {
                    symlink_info = Some(format!("dir:{target_str}"));
                }
                Ok(_) => continue,
                Err(_) => {
                    uncacheable = true;
                    let _ = write!(out, "{root_key}=unresolved:{target_str};");
                    continue;
                }
            }
        } else if !lmeta.is_dir() {
            continue;
        }

        let walked = rewind_core::hash::collect_pythonpath_tree_with_skip_top_rewindpy(
            &root,
            false,
            max_data_files,
            max_data_bytes,
        );
        let mut manifest: Vec<u8> = Vec::new();
        if let Some(info) = symlink_info {
            push_manifest_field(&mut manifest, b"rw-symlink");
            push_manifest_field(&mut manifest, info.as_bytes());
        }
        let mut root_uncacheable = false;
        feed_walked_python_tree(&mut manifest, &walked, &mut root_uncacheable);
        if root_uncacheable {
            push_manifest_field(&mut manifest, b"uncacheable");
            uncacheable = true;
        }
        let d = rewind_core::hash::sha256_hex(&manifest);
        let _ = write!(out, "{root_key}={d};");
    }
    PythonpathSourcesDigest {
        digest: out,
        uncacheable,
    }
}

fn script_import_dir_digest_with_cap(
    worker: &PythonWorker,
    req: &RunRequest,
    max_data_files: usize,
    max_data_bytes: u64,
) -> PythonpathSourcesDigest {
    match crate::project::resolve_external_script_import_dir(
        &worker.project_root,
        &req.target,
        &req.target_kind,
    ) {
        crate::project::ExternalScriptImportDir::None => PythonpathSourcesDigest {
            digest: String::new(),
            uncacheable: false,
        },
        crate::project::ExternalScriptImportDir::Uncacheable => PythonpathSourcesDigest {
            digest: "scriptdir:uncacheable".to_string(),
            uncacheable: true,
        },
        crate::project::ExternalScriptImportDir::Dir(script_dir) => {
            let venv_canon = worker
                .venv_dir
                .as_deref()
                .and_then(|v| fs::canonicalize(v).ok());
            if venv_canon
                .as_deref()
                .is_some_and(|v| is_covered_by_venv_site_packages(v, &script_dir))
            {
                return PythonpathSourcesDigest {
                    digest: String::new(),
                    uncacheable: false,
                };
            }
            let walked = rewind_core::hash::collect_pythonpath_tree_with_skip_top_rewindpy(
                &script_dir,
                false,
                max_data_files,
                max_data_bytes,
            );
            let mut manifest: Vec<u8> = Vec::new();
            push_manifest_field(&mut manifest, b"script-dir");
            push_manifest_field(
                &mut manifest,
                rewind_core::hash::encode_path_lossless(&script_dir).as_bytes(),
            );
            let mut uncacheable = false;
            feed_walked_python_tree(&mut manifest, &walked, &mut uncacheable);
            if uncacheable {
                push_manifest_field(&mut manifest, b"uncacheable");
            }
            PythonpathSourcesDigest {
                digest: format!("scriptdir:{}", rewind_core::hash::sha256_hex(&manifest)),
                uncacheable,
            }
        }
    }
}

#[cfg_attr(not(test), allow(dead_code))]
fn rewindpy_sources_digest(worker: &PythonWorker) -> String {
    rewindpy_sources_digest_with_cap(
        worker,
        rewind_core::hash::MAX_PYTHON_PROJECT_DATA_FILES,
        rewind_core::hash::MAX_PYTHON_PROJECT_DATA_BYTES,
    )
    .digest
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use rewind_core::schema::{
        PerturbationConfig, RuntimeKind, StrategyKind, DEFAULT_WALL_TIMEOUT_MS,
    };
    use std::fs;
    use std::sync::Mutex;

    pub(crate) static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct EnvVarGuard {
        saved: Vec<(&'static str, Option<String>)>,
    }

    impl EnvVarGuard {
        fn new(keys: &[&'static str]) -> Self {
            let saved = keys.iter().map(|&k| (k, env::var(k).ok())).collect();
            Self { saved }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            for (k, v) in &self.saved {
                match v {
                    Some(val) => env::set_var(k, val),
                    None => env::remove_var(k),
                }
            }
        }
    }

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(name: &str) -> Self {
            let path = env::temp_dir().join(format!(
                "rewindpy_worker_test_{}_{}",
                std::process::id(),
                name
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn sample_worker(pythonpath_entries: Vec<PathBuf>) -> PythonWorker {
        PythonWorker {
            has_rewindpy: false,
            python_exe: PathBuf::from("/tmp/.venv/bin/python"),
            venv_dir: Some(PathBuf::from("/tmp/.venv")),
            project_root: PathBuf::from("/tmp/proj"),
            pythonpath_entries,
            use_stacklets: false,
            target_bci_set: Vec::new(),
            surgical: false,
        }
    }

    fn sample_req() -> RunRequest {
        RunRequest {
            runtime: RuntimeKind::Python,
            target: "tests/test_a.py::test_x".to_string(),
            mode: RunMode::Check,
            strategy: StrategyKind::Pct,
            seed: 42,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 30_000_000_000,
            debug: false,
            inputs_hash: "sha256:00".to_string(),
            runtime_version: "3.12.0".to_string(),
            unmanaged_block_ms: 2000,
            target_kind: "pytest".to_string(),
            preempt_on: "line".to_string(),
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".to_string(),
            virtual_cpus: 4,
            timezone: "UTC".to_string(),
            locale: "ROOT".to_string(),
            perturbations: PerturbationConfig::default(),
            pct_horizon: None,
            conflict_sites: Vec::new(),
            first_concurrent_step: None,
            last_concurrent_step: None,
            pass_fast: false,
            no_cache: false,
            wall_timeout_ms: DEFAULT_WALL_TIMEOUT_MS,
            forced_step: None,
            forced_tid: None,
            record_branch_points: false,
            port_isolation: false,
            port_range_base: None,
            port_range_size: None,
            netns: false,
            snapshot: rewind_core::snapshot::SnapshotRunConfig::default(),
            no_warm_pool: false,
        }
    }

    #[test]
    fn cache_launch_fingerprint_tracks_interpreter_cwd_and_rewindpy_sources() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let req = sample_req();
        let root = env::temp_dir().join(format!("rewind-py-fp-{}", std::process::id()));
        let (a, b) = (root.join("a"), root.join("b"));
        for (dir, body) in [(&a, "X = 1\n"), (&b, "X = 2\n")] {
            fs::create_dir_all(dir.join("rewindpy")).unwrap();
            fs::write(dir.join("rewindpy/__init__.py"), body).unwrap();
        }
        let with_a = sample_worker(vec![a.clone()]);
        let fp = with_a.launch_fingerprint(&req);
        assert_eq!(fp, with_a.launch_fingerprint(&req));
        assert_ne!(fp, sample_worker(vec![b.clone()]).launch_fingerprint(&req), "rewindpy sources");
        let mut cwd = with_a.clone();
        cwd.project_root = PathBuf::from("/tmp/other");
        assert_ne!(fp, cwd.launch_fingerprint(&req), "cwd");
        let mut exe = with_a.clone();
        exe.python_exe = PathBuf::from("/usr/bin/python3");
        assert_ne!(fp, exe.launch_fingerprint(&req), "interpreter");
        let mut surgical = with_a.clone();
        surgical.surgical = true;
        assert_ne!(fp, surgical.launch_fingerprint(&req), "surgical env");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn python_worker_sets_pythonhashseed_and_module_invocation() {
        let worker = sample_worker(vec![
            PathBuf::from("/tmp/proj"),
            PathBuf::from("/tmp/repo/python/src"),
        ]);
        let req = sample_req();
        let cmd = worker
            .build_command(
                &req,
                Path::new("/tmp/run"),
                Path::new("/tmp/run/.worker_config.json"),
            )
            .unwrap();
        assert_eq!(cmd.program, "/tmp/.venv/bin/python");
        assert_eq!(cmd.args, vec!["-m", "rewindpy.worker"]);
        let env_val = |key: &str| {
            cmd.env
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.as_str())
                .unwrap()
        };
        assert_eq!(env_val("PYTHONHASHSEED"), "1167460305");
        assert_eq!(env_val("TZ"), "UTC");
        assert_eq!(env_val("LC_ALL"), "C");
    }

    #[test]
    fn python_worker_build_server_command_modes() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvVarGuard::new(&[
            "REWIND_FORK_SERVER",
            "REWIND_WARM_WORKER",
            "REWIND_NO_WARM_POOL",
        ]);
        env::remove_var("REWIND_NO_WARM_POOL");

        env::remove_var("REWIND_FORK_SERVER");
        env::remove_var("REWIND_WARM_WORKER");

        let empty_dir = TempDirGuard::new("no_fork_server");
        let worker_without_server = sample_worker(vec![empty_dir.path.clone()]);
        let req = sample_req();

        let mut installed = sample_worker(vec![]);
        installed.has_rewindpy = true;
        assert_eq!(installed.is_fork_server_enabled(), cfg!(unix));
        env::set_var("REWIND_FORK_SERVER", "1");
        let mut cold = req.clone();
        cold.no_warm_pool = true;
        assert!(installed.build_server_command(&cold).unwrap().is_none());
        env::set_var("REWIND_NO_WARM_POOL", "1");
        assert!(!installed.is_fork_server_enabled());
        env::remove_var("REWIND_NO_WARM_POOL");
        env::remove_var("REWIND_FORK_SERVER");

        // Disabled by default when no fork_server.py exists and env vars are unset.
        assert!(worker_without_server
            .build_server_command(&req)
            .unwrap()
            .is_none());

        // Opt-in via REWIND_FORK_SERVER=1.
        env::set_var("REWIND_FORK_SERVER", "1");
        let cmd = worker_without_server
            .build_server_command(&req)
            .unwrap()
            .expect("REWIND_FORK_SERVER=1 should enable fork server");
        assert_eq!(cmd.program, "/tmp/.venv/bin/python");
        assert_eq!(
            cmd.args,
            [
                "-m",
                "rewindpy.fork_server",
                "--project-root",
                "/tmp/proj",
                "--target-hint",
                "tests/test_a.py::test_x"
            ]
        );
        assert_eq!(
            cmd.env,
            worker_without_server
                .build_command(&req, Path::new(""), Path::new(""))
                .unwrap()
                .env
        );

        // Opt-in via REWIND_WARM_WORKER=true.
        env::remove_var("REWIND_FORK_SERVER");
        env::set_var("REWIND_WARM_WORKER", "true");
        let warm_cmd = worker_without_server
            .build_server_command(&req)
            .unwrap()
            .expect("REWIND_WARM_WORKER=true should enable fork server");
        assert_eq!(
            warm_cmd.args,
            [
                "-m",
                "rewindpy.fork_server",
                "--project-root",
                "/tmp/proj",
                "--target-hint",
                "tests/test_a.py::test_x"
            ]
        );

        // Auto-enabled when fork_server.py exists in pythonpath_entries.
        env::remove_var("REWIND_FORK_SERVER");
        env::remove_var("REWIND_WARM_WORKER");
        let server_dir = TempDirGuard::new("with_fork_server");
        let rewindpy_pkg = server_dir.path.join("rewindpy");
        fs::create_dir_all(&rewindpy_pkg).unwrap();
        fs::write(rewindpy_pkg.join("fork_server.py"), "# stub\n").unwrap();

        let worker_with_server = sample_worker(vec![server_dir.path.clone()]);
        assert_eq!(worker_with_server.is_fork_server_enabled(), cfg!(unix));

        // Explicit opt-out via REWIND_FORK_SERVER=0 overrides fork_server.py and REWIND_WARM_WORKER.
        env::set_var("REWIND_FORK_SERVER", "0");
        env::set_var("REWIND_WARM_WORKER", "1");
        assert!(
            worker_with_server
                .build_server_command(&req)
                .unwrap()
                .is_none(),
            "REWIND_FORK_SERVER=0 must disable fork server"
        );

        // Explicit opt-out via REWIND_WARM_WORKER=0 overrides fork_server.py auto-detection.
        env::remove_var("REWIND_FORK_SERVER");
        env::set_var("REWIND_WARM_WORKER", "0");
        assert!(
            worker_with_server
                .build_server_command(&req)
                .unwrap()
                .is_none(),
            "REWIND_WARM_WORKER=0 must disable fork server even when fork_server.py exists"
        );
    }

    #[test]
    fn python_worker_forwards_turbo_prefix_until_step_and_snapshot_server_modes() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvVarGuard::new(&[
            "REWIND_FORK_SERVER",
            "REWIND_WARM_WORKER",
            "REWIND_NO_WARM_POOL",
        ]);
        env::remove_var("REWIND_NO_WARM_POOL");

        env::remove_var("REWIND_FORK_SERVER");
        env::remove_var("REWIND_WARM_WORKER");
        env::set_var("REWIND_FORK_SERVER", "1");

        let worker = sample_worker(vec![PathBuf::from("/tmp/proj")]);
        let env_lookup = |cmd: &WorkerCommand, key: &str| -> Option<String> {
            cmd.env
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
        };

        // 1. SnapshotMode::None omits REWIND_TURBO_PREFIX_UNTIL_STEP even for Fork/Replay.
        let mut req_none = sample_req();
        req_none.mode = RunMode::Fork {
            parent_run_id: "parent-1".to_string(),
            parent_dir: PathBuf::from("/tmp/parent-1"),
            from_step: 200,
        };
        req_none.snapshot.mode = SnapshotMode::None;
        req_none.snapshot.turbo_prefix_until_step = Some(50);
        let cmd_none = worker
            .build_command(
                &req_none,
                Path::new("/tmp/run"),
                Path::new("/tmp/run/.worker_config.json"),
            )
            .unwrap();
        assert_eq!(
            env_lookup(&cmd_none, "REWIND_TURBO_PREFIX_UNTIL_STEP"),
            None
        );

        // 2. SnapshotMode::Turbo + Fork forwards from_step when >= threshold_steps.
        let mut req_fork = sample_req();
        req_fork.mode = RunMode::Fork {
            parent_run_id: "parent-1".to_string(),
            parent_dir: PathBuf::from("/tmp/parent-1"),
            from_step: 150,
        };
        req_fork.snapshot.mode = SnapshotMode::Turbo;
        req_fork.snapshot.threshold_steps = Some(100);
        let cmd_fork = worker
            .build_command(
                &req_fork,
                Path::new("/tmp/run"),
                Path::new("/tmp/run/.worker_config.json"),
            )
            .unwrap();
        assert_eq!(
            env_lookup(&cmd_fork, "REWIND_TURBO_PREFIX_UNTIL_STEP"),
            Some("150".to_string())
        );

        // 3. forced_step clamps from_step to min(from_step, forced_step - 1).
        let mut req_forced = req_fork.clone();
        req_forced.forced_step = Some(120);
        let cmd_forced = worker
            .build_command(
                &req_forced,
                Path::new("/tmp/run"),
                Path::new("/tmp/run/.worker_config.json"),
            )
            .unwrap();
        assert_eq!(
            env_lookup(&cmd_forced, "REWIND_TURBO_PREFIX_UNTIL_STEP"),
            Some("119".to_string())
        );

        // 4. Below threshold_steps falls back to snapshot.turbo_prefix_until_step (if > 0), or None.
        let mut req_below = req_fork.clone();
        req_below.mode = RunMode::Fork {
            parent_run_id: "parent-1".to_string(),
            parent_dir: PathBuf::from("/tmp/parent-1"),
            from_step: 50,
        };
        let cmd_below_none = worker
            .build_command(
                &req_below,
                Path::new("/tmp/run"),
                Path::new("/tmp/run/.worker_config.json"),
            )
            .unwrap();
        assert_eq!(
            env_lookup(&cmd_below_none, "REWIND_TURBO_PREFIX_UNTIL_STEP"),
            None
        );
        req_below.snapshot.turbo_prefix_until_step = Some(25);
        let cmd_below_fallback = worker
            .build_command(
                &req_below,
                Path::new("/tmp/run"),
                Path::new("/tmp/run/.worker_config.json"),
            )
            .unwrap();
        assert_eq!(
            env_lookup(&cmd_below_fallback, "REWIND_TURBO_PREFIX_UNTIL_STEP"),
            Some("25".to_string())
        );

        // 5. SnapshotMode::Turbo + Replay forwards snapshot.turbo_prefix_until_step (> 0).
        let mut req_replay = sample_req();
        req_replay.mode = RunMode::Replay {
            parent_run_id: "parent-1".to_string(),
            parent_dir: PathBuf::from("/tmp/parent-1"),
        };
        req_replay.snapshot.mode = SnapshotMode::Turbo;
        req_replay.snapshot.turbo_prefix_until_step = Some(75);
        let cmd_replay = worker
            .build_command(
                &req_replay,
                Path::new("/tmp/run"),
                Path::new("/tmp/run/.worker_config.json"),
            )
            .unwrap();
        assert_eq!(
            env_lookup(&cmd_replay, "REWIND_TURBO_PREFIX_UNTIL_STEP"),
            Some("75".to_string())
        );

        // 6. build_server_command enables rewindpy.fork_server for Turbo, returns Ok(None) for Criu and Vm.
        let mut req_server = sample_req();
        req_server.snapshot.mode = SnapshotMode::Turbo;
        let turbo_server = worker
            .build_server_command(&req_server)
            .unwrap()
            .expect("SnapshotMode::Turbo should allow rewindpy.fork_server");
        assert_eq!(
            turbo_server.args,
            [
                "-m",
                "rewindpy.fork_server",
                "--project-root",
                "/tmp/proj",
                "--target-hint",
                "tests/test_a.py::test_x"
            ]
        );

        req_server.snapshot.mode = SnapshotMode::Criu;
        assert!(
            worker.build_server_command(&req_server).unwrap().is_none(),
            "SnapshotMode::Criu must bypass fork_server so prepare_command runs"
        );

        req_server.snapshot.mode = SnapshotMode::Vm;
        assert!(
            worker.build_server_command(&req_server).unwrap().is_none(),
            "SnapshotMode::Vm must bypass fork_server so prepare_command runs"
        );
    }

    #[test]
    fn probe_outcome_binary_layout_and_roundtrip() {
        let mut event_hash = [0u8; 32];
        for (i, b) in event_hash.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(7).wrapping_add(3);
        }
        let outcome = ProbeOutcome {
            status: RunStatus::Fail,
            exit_code: -11,
            steps: 0x0102_0304_0506_0708,
            virtual_time_ns: 987_654_321_012,
            event_count: 42_000,
            flags: PROBE_FLAG_REPLAYABLE
                | PROBE_FLAG_HAD_UNMANAGED
                | PROBE_FLAG_TARGET_REACHED_KNOWN
                | PROBE_FLAG_TARGET_REACHED_VALUE
                | PROBE_FLAG_HAS_JSON_FALLBACK
                | PROBE_FLAG_HAD_EXTERNAL_IO,
            event_hash,
            deciding_step: -1,
        };

        let bytes = outcome.to_bytes();
        assert_eq!(bytes.len(), PROBE_OUTCOME_SIZE);
        assert_eq!(&bytes[0..8], b"RWPO0001");
        assert_eq!(bytes[8], 1);
        assert_eq!(&bytes[9..12], &[0, 0, 0]);
        assert_eq!(&bytes[12..16], &(-11i32).to_le_bytes());
        assert_eq!(&bytes[16..24], &0x0102_0304_0506_0708u64.to_le_bytes());
        assert_eq!(&bytes[24..32], &987_654_321_012u64.to_le_bytes());
        assert_eq!(&bytes[32..40], &42_000u64.to_le_bytes());
        assert_eq!(&bytes[40..44], &outcome.flags.to_le_bytes());
        assert_eq!(&bytes[44..48], &[0, 0, 0, 0]);
        assert_eq!(&bytes[48..80], &event_hash);
        assert_eq!(&bytes[80..88], &(-1i64).to_le_bytes());
        assert_eq!(&bytes[88..96], &[0; 8]);

        let decoded = ProbeOutcome::from_bytes(&bytes).unwrap();
        assert_eq!(decoded, outcome);

        let wr = decoded.to_worker_result();
        assert_eq!(wr.status, RunStatus::Fail);
        assert_eq!(wr.exit_code, -11);
        assert_eq!(wr.steps, 0x0102_0304_0506_0708);
        assert_eq!(wr.virtual_time_ns, 987_654_321_012);
        assert_eq!(wr.event_count, Some(42_000));
        assert_eq!(wr.event_hash.as_deref(), Some(decoded.event_hash_string().as_str()));
        assert!(wr.had_unmanaged);
        assert!(wr.had_external_io);
        assert_eq!(wr.replayable, Some(true));
        assert_eq!(wr.target_reached, Some(true));

        let rebuilt_no_deciding = ProbeOutcome::from_worker_result(&wr, -1, true);
        assert_eq!(rebuilt_no_deciding.deciding_step, -1);
        assert_eq!(rebuilt_no_deciding.flags, outcome.flags);
        assert_eq!(rebuilt_no_deciding.event_hash, event_hash);

        let rebuilt = ProbeOutcome::from_worker_result(&wr, 77, true);
        assert_eq!(rebuilt.deciding_step, 77);
        assert_eq!(
            rebuilt.flags,
            outcome.flags | PROBE_FLAG_HAS_DECIDING_STEP
        );
        assert_eq!(rebuilt.event_hash, event_hash);

        let mut bad_magic = bytes;
        bad_magic[0] = b'X';
        assert!(ProbeOutcome::from_bytes(&bad_magic).is_err());

        let mut bad_status = bytes;
        bad_status[8] = 99;
        assert!(ProbeOutcome::from_bytes(&bad_status).is_err());
        assert!(ProbeOutcome::from_bytes(&bytes[..PROBE_OUTCOME_SIZE - 1]).is_err());
    }

    #[test]
    fn probe_outcome_matches_runner_slot_status_and_flags() {
        use rewind_core::runner::{
            ProbeOutcomeSlot, PROBE_FLAG_HAS_DECIDING_STEP as RUNNER_HAS_DECIDING_STEP,
            PROBE_FLAG_PASS_FAST as RUNNER_PASS_FAST,
            PROBE_FLAG_REPLAYABLE as RUNNER_REPLAYABLE,
            PROBE_FLAG_TARGET_REACHED as RUNNER_TARGET_REACHED,
            PROBE_FLAG_VALID_COMPLETION as RUNNER_VALID_COMPLETION,
        };

        assert_eq!(PROBE_FLAG_TARGET_REACHED as u64, RUNNER_TARGET_REACHED);
        assert_eq!(PROBE_FLAG_REPLAYABLE as u64, RUNNER_REPLAYABLE);
        assert_eq!(PROBE_FLAG_VALID_COMPLETION as u64, RUNNER_VALID_COMPLETION);
        assert_eq!(PROBE_FLAG_HAS_DECIDING_STEP as u64, RUNNER_HAS_DECIDING_STEP);
        assert_eq!(PROBE_FLAG_PASS_FAST as u64, RUNNER_PASS_FAST);

        let statuses = [
            RunStatus::Pass,
            RunStatus::Fail,
            RunStatus::Timeout,
            RunStatus::Deadlock,
            RunStatus::Divergence,
            RunStatus::UnmanagedError,
            RunStatus::HarnessError,
            RunStatus::Error,
        ];
        for status in statuses {
            let slot = ProbeOutcomeSlot {
                status,
                exit_code: 0,
                steps: 10,
                virtual_time_ns: 20,
                event_count: 30,
                flags: (PROBE_FLAG_TARGET_REACHED | PROBE_FLAG_REPLAYABLE | PROBE_FLAG_VALID_COMPLETION)
                    as u64,
                event_hash: [0x22; 32],
                deciding_step: Some(5),
                seed: 0,
            };
            let decoded = ProbeOutcome::from_bytes(&slot.to_bytes()).unwrap();
            assert_eq!(decoded.status, status);
            assert_eq!(decoded.deciding_step, 5);
            let wr = decoded.to_worker_result();
            assert_eq!(wr.target_reached, Some(true));
            assert_eq!(wr.replayable, Some(true));
            assert_eq!(wr.valid_completion, Some(true));
        }
    }

    #[test]
    fn read_probe_outcome_or_json_fast_path_and_fallbacks() {
        // 1. Pass fast-path with binary slot only (no .worker_result.json)
        let dir_pass = TempDirGuard::new("probe_pass_fast");
        let pass_outcome = ProbeOutcome {
            status: RunStatus::Pass,
            exit_code: 0,
            steps: 123,
            virtual_time_ns: 456,
            event_count: 78,
            flags: PROBE_FLAG_REPLAYABLE | PROBE_FLAG_TARGET_REACHED_KNOWN | PROBE_FLAG_TARGET_REACHED_VALUE,
            event_hash: [0xab; 32],
            deciding_step: -1,
        };
        let slot_file = dir_pass.path.join("slots.bin");
        pass_outcome.write_to_slot(&slot_file, 2).unwrap();
        let res_pass = read_probe_outcome_or_json(&dir_pass.path, Some(&slot_file), 2).unwrap();
        assert_eq!(res_pass.status, RunStatus::Pass);
        assert_eq!(res_pass.steps, 123);
        assert_eq!(res_pass.event_count, Some(78));
        assert_eq!(res_pass.event_hash, Some(format!("sha256:{}", "ab".repeat(32))));
        assert_eq!(res_pass.target_reached, Some(true));

        // 2. Non-Pass falls back to .worker_result.json when present for rich FailureInfo
        let dir_fail = TempDirGuard::new("probe_fail_fallback");
        let fail_outcome = ProbeOutcome {
            status: RunStatus::Fail,
            exit_code: 1,
            steps: 55,
            virtual_time_ns: 999,
            event_count: 10,
            flags: PROBE_FLAG_REPLAYABLE | PROBE_FLAG_HAS_JSON_FALLBACK,
            event_hash: [0x11; 32],
            deciding_step: 42,
        };
        fail_outcome
            .write_to_slot(&dir_fail.path.join(PROBE_OUTCOME_FILENAME), 0)
            .unwrap();
        let rich_json = serde_json::json!({
            "status": "fail",
            "exitCode": 1,
            "steps": 55,
            "virtualTimeNs": 999,
            "eventCount": 10,
            "eventHash": format!("sha256:{}", "11".repeat(32)),
            "failure": {
                "kind": "assertion_failure",
                "message": "boom",
                "step": 42,
                "thread": "T1",
                "location": null,
                "deadlock": null,
                "divergence": null
            },
            "replayable": true
        });
        fs::write(
            dir_fail.path.join(".worker_result.json"),
            serde_json::to_string(&rich_json).unwrap(),
        )
        .unwrap();
        let res_fail = read_probe_outcome_or_json(&dir_fail.path, None, 0).unwrap();
        assert_eq!(res_fail.status, RunStatus::Fail);
        assert_eq!(res_fail.failure.as_ref().unwrap().message, "boom");
        assert_eq!(res_fail.failure.as_ref().unwrap().step, Some(42));

        // 3. Legacy worker with only .worker_result.json (no binary slot)
        let dir_legacy = TempDirGuard::new("probe_legacy_json");
        fs::write(
            dir_legacy.path.join(".worker_result.json"),
            serde_json::to_string(&rich_json).unwrap(),
        )
        .unwrap();
        let res_legacy = read_probe_outcome_or_json(&dir_legacy.path, None, 0).unwrap();
        assert_eq!(res_legacy.status, RunStatus::Fail);
        assert_eq!(res_legacy.failure.as_ref().unwrap().kind, "assertion_failure");
    }

    #[test]
    fn python_worker_forwards_wave2c_flags_and_probe_outcome_path() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvVarGuard::new(&["REWIND_BINARY_IPC"]);
        env::remove_var("REWIND_BINARY_IPC");

        let mut worker = sample_worker(vec![PathBuf::from("/tmp/proj")]);
        worker.use_stacklets = true;
        worker.target_bci_set = vec!["foo.py:12@4".to_string(), "bar.py:30@8".to_string()];
        worker.surgical = true;

        let mut req = sample_req();
        req.pass_fast = true;
        let run_dir = PathBuf::from("/tmp/run_fast");
        let cmd = worker
            .build_command(&req, &run_dir, Path::new("/tmp/run_fast/.worker_config.json"))
            .unwrap();

        let env_lookup = |key: &str| -> Option<String> {
            cmd.env
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(env_lookup("REWIND_USE_STACKLETS").as_deref(), Some("1"));
        assert_eq!(
            env_lookup("REWIND_TARGET_BCI_SET").as_deref(),
            Some("foo.py:12@4,bar.py:30@8")
        );
        assert_eq!(env_lookup("REWIND_STRATEGY").as_deref(), Some("surgical"));
        assert_eq!(
            env_lookup("REWIND_PROBE_OUTCOME_PATH").as_deref(),
            Some(
                run_dir
                    .join(PROBE_OUTCOME_FILENAME)
                    .to_string_lossy()
                    .as_ref()
            )
        );
    }

    #[test]
    fn python_worker_server_command_keys_pythonhashseed_by_seed_and_respects_scrub_env() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvVarGuard::new(&["REWIND_FORK_SERVER", "REWIND_NO_WARM_POOL"]);
        env::remove_var("REWIND_NO_WARM_POOL");
        env::set_var("REWIND_FORK_SERVER", "1");

        let worker = sample_worker(vec![PathBuf::from("/tmp/proj")]);
        let mut req0 = sample_req();
        req0.seed = 0;
        let mut req1 = sample_req();
        req1.seed = 1;

        let srv0 = worker.build_server_command(&req0).unwrap().unwrap();
        let srv1 = worker.build_server_command(&req1).unwrap().unwrap();
        let hash_of = |cmd: &WorkerCommand| {
            cmd.env
                .iter()
                .rev()
                .find(|(k, _)| k == "PYTHONHASHSEED")
                .map(|(_, v)| v.clone())
                .unwrap()
        };
        assert_eq!(hash_of(&srv0), PythonWorker::expected_python_hash_seed(0));
        assert_eq!(hash_of(&srv1), PythonWorker::expected_python_hash_seed(1));
        assert_ne!(hash_of(&srv0), hash_of(&srv1));

        let mut scrub = req0.clone();
        scrub.perturbations.scrub_env = true;
        assert!(worker.build_server_command(&scrub).unwrap().is_none());
    }

    #[test]
    fn python_worker_launch_fingerprint_includes_ambient_execution_overrides_unless_scrubbed() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvVarGuard::new(&[
            "REWIND_CLOCK_EPOCH_NS",
            "REWIND_CLOCK_EPOCH_MS",
            "REWIND_VIRTUAL_EPOCH_MS",
            "REWIND_CLOCK_EPOCH_PRESET",
            "REWIND_SLEEP_SCALE",
            "REWIND_QUEUE_DELAY_MS",
        ]);
        for key in [
            "REWIND_CLOCK_EPOCH_NS",
            "REWIND_CLOCK_EPOCH_MS",
            "REWIND_VIRTUAL_EPOCH_MS",
            "REWIND_CLOCK_EPOCH_PRESET",
            "REWIND_SLEEP_SCALE",
            "REWIND_QUEUE_DELAY_MS",
        ] {
            env::remove_var(key);
        }

        let worker = sample_worker(vec![PathBuf::from("/tmp/proj")]);
        let req = sample_req();
        let base_fp = worker.launch_fingerprint(&req);

        for (key, val) in [
            ("REWIND_CLOCK_EPOCH_NS", "1750000000000000"),
            ("REWIND_CLOCK_EPOCH_MS", "1750000000000"),
            ("REWIND_VIRTUAL_EPOCH_MS", "1750000000001"),
            ("REWIND_CLOCK_EPOCH_PRESET", "y2038"),
            ("REWIND_SLEEP_SCALE", "0x"),
            ("REWIND_QUEUE_DELAY_MS", "15"),
        ] {
            env::set_var(key, val);
            let fp = worker.launch_fingerprint(&req);
            assert_ne!(fp, base_fp, "{key}={val} must change launch_fingerprint");
            env::remove_var(key);
        }

        env::set_var("REWIND_CLOCK_EPOCH_NS", "1750000000000000");
        let mut scrub_req = req.clone();
        scrub_req.perturbations.scrub_env = true;
        let scrub_fp = worker.launch_fingerprint(&scrub_req);
        env::remove_var("REWIND_CLOCK_EPOCH_NS");
        assert_eq!(scrub_fp, worker.launch_fingerprint(&scrub_req));
    }

    #[test]
    fn python_worker_launch_fingerprint_tracks_external_pythonpath_sources() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvVarGuard::new(&["PYTHONPATH"]);
        env::remove_var("PYTHONPATH");

        let ws = TempDirGuard::new("pp_ws_fp");
        let app = ws.path.join("app");
        let sibling_src = ws.path.join("shared/src");
        let ambient_src = ws.path.join("ambient/src");
        fs::create_dir_all(&app).unwrap();
        fs::create_dir_all(sibling_src.join("shared")).unwrap();
        fs::create_dir_all(ambient_src.join("amb")).unwrap();
        fs::write(sibling_src.join("shared/helper.py"), "X = 1\n").unwrap();
        fs::write(ambient_src.join("amb/util.py"), "Y = 1\n").unwrap();

        let mut worker = sample_worker(vec![app.clone(), sibling_src.clone()]);
        worker.project_root = app;
        let req = sample_req();

        let fp1 = worker.launch_fingerprint(&req);
        fs::write(sibling_src.join("shared/helper.py"), "X = 2\n").unwrap();
        let fp2 = worker.launch_fingerprint(&req);
        assert_ne!(
            fp1, fp2,
            "editing sibling package on worker pythonpath_entries must alter launch_fingerprint"
        );

        let joined_ambient = env::join_paths([&ambient_src]).unwrap();
        env::set_var("PYTHONPATH", &joined_ambient);
        let fp3 = worker.launch_fingerprint(&req);
        assert_ne!(fp2, fp3);
        fs::write(ambient_src.join("amb/util.py"), "Y = 2\n").unwrap();
        let fp4 = worker.launch_fingerprint(&req);
        assert_ne!(
            fp3, fp4,
            "editing package on ambient PYTHONPATH must alter launch_fingerprint"
        );
    }

    #[test]
    fn r_rust_02_pythonpath_archives_hashed_and_broken_entries_uncacheable() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvVarGuard::new(&["PYTHONPATH"]);
        env::remove_var("PYTHONPATH");

        let ws = TempDirGuard::new("pp_archives_uncacheable");
        let app = ws.path.join("app");
        let ext = ws.path.join("ext");
        let vendor = app.join("vendor");
        fs::create_dir_all(&vendor).unwrap();
        fs::create_dir_all(&ext).unwrap();

        let zip_dep = ext.join("bundle.zip");
        let egg_dep = ext.join("pkg.egg");
        let whl_inside_proj = vendor.join("inner.whl");
        fs::write(&zip_dep, b"PK\x03\x04zip-v1").unwrap();
        fs::write(&egg_dep, b"PK\x03\x04egg-v1").unwrap();
        fs::write(&whl_inside_proj, b"PK\x03\x04whl-v1").unwrap();

        let mut worker = sample_worker(vec![app.clone(), zip_dep.clone()]);
        worker.project_root = app.clone();
        let req = sample_req();

        let joined_ambient = env::join_paths([&egg_dep, &whl_inside_proj]).unwrap();
        env::set_var("PYTHONPATH", &joined_ambient);

        let fp1 = worker.launch_fingerprint(&req);
        assert!(
            !rewind_core::hash::is_uncacheable_inputs_hash(&fp1),
            "valid archive entries on PYTHONPATH must be cacheable: {fp1}"
        );

        // Mutating `.zip` in `pythonpath_entries` must change launch_fingerprint.
        fs::write(&zip_dep, b"PK\x03\x04zip-v2").unwrap();
        let fp2 = worker.launch_fingerprint(&req);
        assert_ne!(fp1, fp2, "editing .zip on PYTHONPATH must alter launch_fingerprint");

        // Mutating `.egg` on ambient PYTHONPATH must change launch_fingerprint.
        fs::write(&egg_dep, b"PK\x03\x04egg-v2").unwrap();
        let fp3 = worker.launch_fingerprint(&req);
        assert_ne!(fp2, fp3, "editing .egg on PYTHONPATH must alter launch_fingerprint");

        // Mutating `.whl` inside `project_root` on PYTHONPATH must change launch_fingerprint.
        fs::write(&whl_inside_proj, b"PK\x03\x04whl-v2").unwrap();
        let fp4 = worker.launch_fingerprint(&req);
        assert_ne!(
            fp3, fp4,
            "editing .whl inside project_root on PYTHONPATH must alter launch_fingerprint"
        );

        // Broken symlink on PYTHONPATH marks launch_fingerprint uncacheable.
        #[cfg(unix)]
        {
            use std::os::unix::fs::{symlink, PermissionsExt};

            let broken_link = ext.join("broken.whl");
            symlink(ext.join("does_not_exist.whl"), &broken_link).unwrap();
            env::set_var("PYTHONPATH", &broken_link);
            let fp_broken = worker.launch_fingerprint(&req);
            assert!(
                rewind_core::hash::is_uncacheable_inputs_hash(&fp_broken),
                "broken symlink on PYTHONPATH must mark launch_fingerprint uncacheable: {fp_broken}"
            );

            // Broken symlink inside an external PYTHONPATH dir marks uncacheable.
            let broken_dir = ext.join("broken_dir");
            fs::create_dir_all(&broken_dir).unwrap();
            symlink(ext.join("missing.py"), broken_dir.join("dangling.py")).unwrap();
            env::set_var("PYTHONPATH", &broken_dir);
            let fp_broken_dir = worker.launch_fingerprint(&req);
            assert!(
                rewind_core::hash::is_uncacheable_inputs_hash(&fp_broken_dir),
                "broken symlink inside external PYTHONPATH dir must mark uncacheable: {fp_broken_dir}"
            );
            fs::remove_dir_all(&broken_dir).unwrap();

            // Unreadable `.zip` file (`chmod 000`) marks launch_fingerprint uncacheable when enforced.
            let locked_zip = ext.join("locked.zip");
            fs::write(&locked_zip, b"PK\x03\x04locked").unwrap();
            fs::set_permissions(&locked_zip, fs::Permissions::from_mode(0o000)).unwrap();
            if fs::read(&locked_zip).is_err() {
                env::set_var("PYTHONPATH", &locked_zip);
                let fp_locked = worker.launch_fingerprint(&req);
                assert!(
                    rewind_core::hash::is_uncacheable_inputs_hash(&fp_locked),
                    "unreadable archive on PYTHONPATH must mark uncacheable: {fp_locked}"
                );
            }
            let _ = fs::set_permissions(&locked_zip, fs::Permissions::from_mode(0o644));

            // Unreadable external PYTHONPATH directory (`chmod 000`) marks uncacheable when enforced.
            let locked_dir = ext.join("locked_dir");
            fs::create_dir_all(&locked_dir).unwrap();
            fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o000)).unwrap();
            if fs::read_dir(&locked_dir).is_err() {
                env::set_var("PYTHONPATH", &locked_dir);
                let fp_locked_dir = worker.launch_fingerprint(&req);
                assert!(
                    rewind_core::hash::is_uncacheable_inputs_hash(&fp_locked_dir),
                    "unreadable directory on PYTHONPATH must mark uncacheable: {fp_locked_dir}"
                );
            }
            let _ = fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o755));
        }
    }

    #[test]
    fn r_rust_03_relative_ambient_pythonpath_resolved_against_project_root() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvVarGuard::new(&["PYTHONPATH"]);
        env::remove_var("PYTHONPATH");

        let ws = TempDirGuard::new("pp_rel_project_root");
        let app = ws.path.join("app");
        let vendor = app.join("vendor");
        let shared_src = ws.path.join("shared/src");
        fs::create_dir_all(&vendor).unwrap();
        fs::create_dir_all(shared_src.join("shared")).unwrap();

        let rel_whl = vendor.join("dep.whl");
        let shared_py = shared_src.join("shared/mod_a.py");
        fs::write(&rel_whl, b"PK\x03\x04rel-whl-v1").unwrap();
        fs::write(&shared_py, "VAL = 1\n").unwrap();

        // `ws` lives in temp_dir, distinct from CLI CWD (`env::current_dir()`).
        assert_ne!(env::current_dir().unwrap(), app);

        let mut worker = sample_worker(vec![app.clone()]);
        worker.project_root = app.clone();
        let req = sample_req();

        let rel_entries = env::join_paths(["vendor/dep.whl", "../shared/src"]).unwrap();
        env::set_var("PYTHONPATH", &rel_entries);

        // Launch command receives the exact resolved paths rooted at `self.project_root`.
        let cmd = worker
            .build_command(
                &req,
                Path::new("/tmp/run"),
                Path::new("/tmp/run/.worker_config.json"),
            )
            .unwrap();
        assert_eq!(cmd.cwd.as_deref(), Some(app.as_path()));
        let launched_pp = cmd
            .env
            .iter()
            .find(|(k, _)| k == "PYTHONPATH")
            .map(|(_, v)| v.as_str())
            .unwrap();
        let launched_paths: Vec<PathBuf> = env::split_paths(launched_pp).collect();
        assert_eq!(
            launched_paths,
            vec![app.clone(), rel_whl.clone(), shared_src.clone()],
            "relative PYTHONPATH entries must resolve against self.project_root"
        );

        // Hashing resolves against `self.project_root` identically, so edits invalidate launch_fingerprint.
        let fp1 = worker.launch_fingerprint(&req);
        assert!(!rewind_core::hash::is_uncacheable_inputs_hash(&fp1));
        fs::write(&rel_whl, b"PK\x03\x04rel-whl-v2").unwrap();
        let fp2 = worker.launch_fingerprint(&req);
        assert_ne!(
            fp1, fp2,
            "mutating relative vendor/dep.whl resolved against project_root must change launch_fingerprint"
        );
        fs::write(&shared_py, "VAL = 2\n").unwrap();
        let fp3 = worker.launch_fingerprint(&req);
        assert_ne!(
            fp2, fp3,
            "mutating relative ../shared/src resolved against project_root must change launch_fingerprint"
        );
    }

    #[test]
    fn s_rust_01_python_worker_launch_fingerprint_tracks_venv_site_packages_and_editable_deps() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvVarGuard::new(&["PYTHONPATH"]);
        env::remove_var("PYTHONPATH");

        let ws = TempDirGuard::new("venv_site_packages_fp");
        let proj = ws.path.join("app");
        let venv = proj.join(".venv");
        let sp = venv.join("lib/python3.12/site-packages");
        let dist_info = sp.join("mydep-1.0.0.dist-info");
        let pkg_dir = sp.join("mydep");
        let editable_dir = ws.path.join("editable_dep");
        fs::create_dir_all(&proj).unwrap();
        fs::create_dir_all(venv.join("bin")).unwrap();
        fs::create_dir_all(&dist_info).unwrap();
        fs::create_dir_all(&pkg_dir).unwrap();
        fs::create_dir_all(editable_dir.join("ed")).unwrap();

        fs::write(venv.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
        let py_exe = venv.join("bin/python");
        fs::write(&py_exe, "#!/bin/sh\n").unwrap();
        fs::write(dist_info.join("METADATA"), "Name: mydep\nVersion: 1.0.0\n").unwrap();
        fs::write(dist_info.join("RECORD"), "mydep/__init__.py,sha256=111,8\n").unwrap();
        fs::write(pkg_dir.join("__init__.py"), "VER = 1\n").unwrap();
        fs::write(editable_dir.join("ed/__init__.py"), "ED = 1\n").unwrap();
        fs::write(sp.join("editable.pth"), format!("{}\n", editable_dir.display())).unwrap();

        let worker = PythonWorker {
            has_rewindpy: false,
            python_exe: py_exe.clone(),
            venv_dir: Some(venv.clone()),
            project_root: proj.clone(),
            pythonpath_entries: vec![proj.clone()],
            use_stacklets: false,
            target_bci_set: Vec::new(),
            surgical: false,
        };
        let req = sample_req();

        let fp1 = worker.launch_fingerprint(&req);
        assert!(!rewind_core::hash::is_uncacheable_inputs_hash(&fp1));

        // Even when `venv_dir` is omitted, `python_exe` infers the venv cleanly.
        let mut inferred_worker = worker.clone();
        inferred_worker.venv_dir = None;
        let inferred_fp1 = inferred_worker.launch_fingerprint(&req);

        // Replacing/mutating installed dependency code or metadata invalidates launch_fingerprint.
        fs::write(pkg_dir.join("__init__.py"), "VER = 2\n").unwrap();
        let fp2 = worker.launch_fingerprint(&req);
        assert_ne!(fp1, fp2);
        assert_ne!(inferred_fp1, inferred_worker.launch_fingerprint(&req));

        fs::write(dist_info.join("METADATA"), "Name: mydep\nVersion: 1.0.1\n").unwrap();
        let fp3 = worker.launch_fingerprint(&req);
        assert_ne!(fp2, fp3);

        // Mutating an editable target referenced by `.pth` invalidates launch_fingerprint.
        fs::write(editable_dir.join("ed/__init__.py"), "ED = 2\n").unwrap();
        let fp4 = worker.launch_fingerprint(&req);
        assert_ne!(fp3, fp4);

        // Broken symlink inside site-packages marks launch_fingerprint uncacheable.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(ws.path.join("missing.py"), sp.join("broken.py")).unwrap();
            let fp_broken = worker.launch_fingerprint(&req);
            assert!(rewind_core::hash::is_uncacheable_inputs_hash(&fp_broken));
        }
    }

    #[test]
    fn t_rust_02_pythonpath_native_extensions_invalidate_launch_fingerprint() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvVarGuard::new(&["PYTHONPATH"]);
        env::remove_var("PYTHONPATH");

        let ws = TempDirGuard::new("pp_native_ext_fp");
        let app = ws.path.join("app");
        let ext_dir = ws.path.join("native_lib");
        fs::create_dir_all(&app).unwrap();
        fs::create_dir_all(ext_dir.join("pkg")).unwrap();

        let so_file = ext_dir.join("pkg/_mod.so");
        let dylib_file = ext_dir.join("pkg/libhelper.dylib");
        let pyd_file = ext_dir.join("pkg/_win.pyd");
        let dll_file = ext_dir.join("pkg/helper.dll");
        fs::write(&so_file, b"SO-v1").unwrap();
        fs::write(&dylib_file, b"DYLIB-v1").unwrap();
        fs::write(&pyd_file, b"PYD-v1").unwrap();
        fs::write(&dll_file, b"DLL-v1").unwrap();

        let mut worker = sample_worker(vec![app.clone(), ext_dir.clone()]);
        worker.project_root = app;
        let req = sample_req();

        let fp0 = worker.launch_fingerprint(&req);
        assert!(!rewind_core::hash::is_uncacheable_inputs_hash(&fp0));

        fs::write(&so_file, b"SO-v2").unwrap();
        let fp1 = worker.launch_fingerprint(&req);
        assert_ne!(fp0, fp1, "rebuilding .so in PYTHONPATH dir must invalidate launch_fingerprint");

        fs::write(&dylib_file, b"DYLIB-v2").unwrap();
        let fp2 = worker.launch_fingerprint(&req);
        assert_ne!(fp1, fp2, "rebuilding .dylib in PYTHONPATH dir must invalidate launch_fingerprint");

        fs::write(&pyd_file, b"PYD-v2").unwrap();
        let fp3 = worker.launch_fingerprint(&req);
        assert_ne!(fp2, fp3, "rebuilding .pyd in PYTHONPATH dir must invalidate launch_fingerprint");

        fs::write(&dll_file, b"DLL-v2").unwrap();
        let fp4 = worker.launch_fingerprint(&req);
        assert_ne!(fp3, fp4, "rebuilding .dll in PYTHONPATH dir must invalidate launch_fingerprint");

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let real_so = ws.path.join("real_ext.so");
            fs::write(&real_so, b"LINK-SO-v1").unwrap();
            symlink(&real_so, ext_dir.join("pkg/_linked.so")).unwrap();
            let fp_link1 = worker.launch_fingerprint(&req);
            fs::write(&real_so, b"LINK-SO-v2").unwrap();
            let fp_link2 = worker.launch_fingerprint(&req);
            assert_ne!(
                fp_link1, fp_link2,
                "mutating symlinked .so target inside PYTHONPATH dir must invalidate launch_fingerprint"
            );
        }
    }

    #[test]
    fn u_rust_05_pythonpath_hashes_target_packages_and_skips_cargo_target() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvVarGuard::new(&["PYTHONPATH"]);
        env::remove_var("PYTHONPATH");

        let ws = TempDirGuard::new("pp_target_pkg");
        let app = ws.path.join("app");
        let ext_py = ws.path.join("ext_py");
        let ext_rust = ws.path.join("ext_rust");
        fs::create_dir_all(&app).unwrap();
        fs::create_dir_all(ext_py.join("target")).unwrap();
        fs::create_dir_all(ext_rust.join("target/debug")).unwrap();

        let target_init = ext_py.join("target/__init__.py");
        fs::write(&target_init, "T = 1\n").unwrap();
        fs::write(ext_rust.join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        fs::write(ext_rust.join("target/CACHEDIR.TAG"), "Signature: 8a477f597d28d172789f06886806bc55\n").unwrap();
        fs::write(ext_rust.join("target/debug/libx.rlib"), b"RLIB-1").unwrap();

        let mut worker = sample_worker(vec![app.clone(), ext_py, ext_rust.clone()]);
        worker.project_root = app;
        let req = sample_req();

        let fp1 = worker.launch_fingerprint(&req);
        fs::write(ext_rust.join("target/debug/libx.rlib"), b"RLIB-2").unwrap();
        assert_eq!(
            fp1,
            worker.launch_fingerprint(&req),
            "Cargo target/ build dir without Python files on PYTHONPATH must stay ignored"
        );

        fs::write(&target_init, "T = 2\n").unwrap();
        let fp2 = worker.launch_fingerprint(&req);
        assert_ne!(
            fp1, fp2,
            "mutating Python package named `target` on PYTHONPATH must invalidate launch_fingerprint"
        );
    }

    #[test]
    fn u_rust_06_pythonpath_hashes_sourceless_pyc_outside_pycache() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvVarGuard::new(&["PYTHONPATH"]);
        env::remove_var("PYTHONPATH");

        let ws = TempDirGuard::new("pp_sourceless_pyc");
        let app = ws.path.join("app");
        let ext = ws.path.join("ext");
        fs::create_dir_all(&app).unwrap();
        fs::create_dir_all(ext.join("pkg/__pycache__")).unwrap();

        let sourceless = ext.join("pkg/compiled.pyc");
        let cached = ext.join("pkg/__pycache__/ignored.cpython-312.pyc");
        fs::write(&sourceless, b"PYC-v1").unwrap();
        fs::write(&cached, b"CACHE-v1").unwrap();

        let mut worker = sample_worker(vec![app.clone(), ext]);
        worker.project_root = app;
        let req = sample_req();

        let fp1 = worker.launch_fingerprint(&req);
        fs::write(&cached, b"CACHE-v2").unwrap();
        assert_eq!(fp1, worker.launch_fingerprint(&req));

        fs::write(&sourceless, b"PYC-v2").unwrap();
        let fp2 = worker.launch_fingerprint(&req);
        assert_ne!(
            fp1, fp2,
            "mutating sourceless .pyc outside __pycache__ on PYTHONPATH must invalidate launch_fingerprint"
        );
    }

    #[test]
    fn v_rust_05_python_worker_tracks_site_packages_sourceless_pyc_outside_pycache() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvVarGuard::new(&["PYTHONPATH"]);
        env::remove_var("PYTHONPATH");

        let ws = TempDirGuard::new("venv_sourceless_pyc");
        let proj = ws.path.join("proj");
        let venv = proj.join(".venv");
        let sp = venv.join("lib/python3.12/site-packages");
        let pkg = sp.join("pkg");
        fs::create_dir_all(&proj).unwrap();
        fs::create_dir_all(pkg.join("__pycache__")).unwrap();
        fs::write(venv.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
        let top_pyc = sp.join("top_mod.pyc");
        let pkg_pyc = pkg.join("compiled.pyc");
        let pycache_pyc = pkg.join("__pycache__/cached.cpython-312.pyc");
        fs::write(&top_pyc, b"TOP-v1").unwrap();
        fs::write(&pkg_pyc, b"PKG-v1").unwrap();
        fs::write(&pycache_pyc, b"CACHE-v1").unwrap();

        let mut worker = sample_worker(vec![]);
        worker.project_root = proj;
        worker.python_exe = venv.join("bin/python");
        worker.venv_dir = Some(venv);
        let req = sample_req();

        let fp1 = worker.launch_fingerprint(&req);
        assert!(!rewind_core::hash::is_uncacheable_inputs_hash(&fp1));

        fs::write(&pycache_pyc, b"CACHE-v2").unwrap();
        assert_eq!(fp1, worker.launch_fingerprint(&req));

        fs::write(&top_pyc, b"TOP-v2").unwrap();
        let fp2 = worker.launch_fingerprint(&req);
        assert_ne!(fp1, fp2);

        fs::write(&pkg_pyc, b"PKG-v2").unwrap();
        let fp3 = worker.launch_fingerprint(&req);
        assert_ne!(fp2, fp3);
    }

    #[test]
    fn v_rust_06_python_worker_executable_pth_marks_launch_fingerprint_uncacheable() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvVarGuard::new(&["PYTHONPATH"]);
        env::remove_var("PYTHONPATH");

        let ws = TempDirGuard::new("venv_exec_pth");
        let proj = ws.path.join("proj");
        let venv = proj.join(".venv");
        let sp = venv.join("lib/python3.12/site-packages");
        let ext = ws.path.join("ext");
        fs::create_dir_all(&proj).unwrap();
        fs::create_dir_all(&sp).unwrap();
        fs::create_dir_all(ext.join("ed")).unwrap();
        fs::write(venv.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
        fs::write(ext.join("ed/__init__.py"), "VAL = 1\n").unwrap();

        let mut worker = sample_worker(vec![]);
        worker.project_root = proj;
        worker.python_exe = venv.join("bin/python");
        worker.venv_dir = Some(venv);
        let req = sample_req();

        // Static setuptools editable finder stays cacheable and tracks target edits.
        fs::write(
            sp.join("__editable__.ed-1.0.pth"),
            "import __editable___ed_1_0_finder; __editable___ed_1_0_finder.install()\n",
        )
        .unwrap();
        fs::write(
            sp.join("__editable___ed_1_0_finder.py"),
            format!(
                "import sys\nMAPPING = {{\"ed\": \"{}\"}}\ndef install():\n    sys.meta_path.append(None)\n",
                ext.join("ed/__init__.py").display()
            ),
        )
        .unwrap();
        let fp1 = worker.launch_fingerprint(&req);
        assert!(!rewind_core::hash::is_uncacheable_inputs_hash(&fp1));

        fs::write(ext.join("ed/__init__.py"), "VAL = 2\n").unwrap();
        let fp2 = worker.launch_fingerprint(&req);
        assert_ne!(fp1, fp2);

        // Arbitrary executable `.pth` import line marks launch_fingerprint uncacheable.
        fs::write(
            sp.join("custom_exec.pth"),
            "import sys; sys.path.append('/tmp/arbitrary_ext')\n",
        )
        .unwrap();
        let fp_exec = worker.launch_fingerprint(&req);
        assert!(rewind_core::hash::is_uncacheable_inputs_hash(&fp_exec));
    }

    #[test]
    fn w_rust_03_python_worker_launch_fingerprint_tracks_user_site_and_flags() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvVarGuard::new(&[
            "PYTHONPATH",
            "PYTHONUSERBASE",
            "PYTHONNOUSERSITE",
            "PYTHONHOME",
            "HOME",
        ]);
        env::remove_var("PYTHONPATH");
        env::remove_var("PYTHONUSERBASE");
        env::remove_var("PYTHONNOUSERSITE");
        env::remove_var("PYTHONHOME");

        let ws = TempDirGuard::new("w_rust_03_user_site");
        let proj = ws.path.join("proj");
        let fake_sys = ws.path.join("fake_sys");
        let fake_sys_bin = fake_sys.join("bin");
        let fake_home = ws.path.join("home");
        let std_user_sp = fake_home.join(".local/lib/python3.12/site-packages");
        let custom_base = ws.path.join("custom_base");
        let custom_sp = custom_base.join("lib/python3.12/site-packages");
        fs::create_dir_all(&proj).unwrap();
        fs::create_dir_all(&fake_sys_bin).unwrap();
        fs::create_dir_all(&std_user_sp).unwrap();
        fs::create_dir_all(&custom_sp).unwrap();
        fs::write(std_user_sp.join("home_mod.py"), "H = 1\n").unwrap();
        fs::write(custom_sp.join("custom_mod.py"), "C = 1\n").unwrap();

        env::set_var("HOME", &fake_home);

        // 1. Running without a venv tracks standard HOME user-site.
        let mut no_venv_worker = sample_worker(vec![proj.clone()]);
        no_venv_worker.project_root = proj.clone();
        no_venv_worker.python_exe = fake_sys_bin.join("python3");
        no_venv_worker.venv_dir = None;
        let req = sample_req();

        let fp_home1 = no_venv_worker.launch_fingerprint(&req);
        assert!(!rewind_core::hash::is_uncacheable_inputs_hash(&fp_home1));
        fs::write(std_user_sp.join("home_mod.py"), "H = 2\n").unwrap();
        let fp_home2 = no_venv_worker.launch_fingerprint(&req);
        assert_ne!(fp_home1, fp_home2);

        // 2. PYTHONUSERBASE overrides standard user-site location (including relative path).
        env::set_var("PYTHONUSERBASE", &custom_base);
        let fp_ub1 = no_venv_worker.launch_fingerprint(&req);
        assert!(!rewind_core::hash::is_uncacheable_inputs_hash(&fp_ub1));
        fs::write(custom_sp.join("custom_mod.py"), "C = 2\n").unwrap();
        let fp_ub2 = no_venv_worker.launch_fingerprint(&req);
        assert_ne!(fp_ub1, fp_ub2);

        // PYTHONNOUSERSITE=0 keeps user-site enabled; PYTHONNOUSERSITE=1 disables it.
        env::set_var("PYTHONNOUSERSITE", "0");
        let fp_nousersite_zero = no_venv_worker.launch_fingerprint(&req);
        fs::write(custom_sp.join("custom_mod.py"), "C = 3\n").unwrap();
        assert_ne!(
            fp_nousersite_zero,
            no_venv_worker.launch_fingerprint(&req),
            "PYTHONNOUSERSITE=0 keeps user-site enabled in CPython"
        );

        env::set_var("PYTHONNOUSERSITE", "1");
        let fp_disabled1 = no_venv_worker.launch_fingerprint(&req);
        fs::write(custom_sp.join("custom_mod.py"), "C = 4\n").unwrap();
        assert_eq!(
            fp_disabled1,
            no_venv_worker.launch_fingerprint(&req),
            "PYTHONNOUSERSITE=1 disables user-site hashing"
        );
        env::remove_var("PYTHONNOUSERSITE");

        // `-s` / `-I` flags disable user-site.
        assert!(!python_args_disable_user_site(&["-m".into(), "rewindpy.worker".into()]));
        assert!(python_args_disable_user_site(&["-s".into(), "-m".into(), "rewindpy.worker".into()]));
        assert!(python_args_disable_user_site(&["-I".into(), "-m".into(), "rewindpy.worker".into()]));
        assert!(python_args_disable_user_site(&["-Es".into(), "-m".into(), "rewindpy.worker".into()]));
        assert!(!python_args_disable_user_site(&["-Wignore".into(), "-m".into(), "rewindpy.worker".into()]));

        // 3. Venv with `include-system-site-packages = true` tracks BOTH venv and user-site;
        //    `include-system-site-packages = false` ignores user-site.
        let venv = proj.join(".venv");
        let venv_sp = venv.join("lib/python3.12/site-packages");
        fs::create_dir_all(venv.join("bin")).unwrap();
        fs::create_dir_all(&venv_sp).unwrap();
        fs::write(venv_sp.join("vmod.py"), "V = 1\n").unwrap();
        fs::write(
            venv.join("pyvenv.cfg"),
            format!(
                "home = {}\ninclude-system-site-packages = false\n",
                fake_sys_bin.display()
            ),
        )
        .unwrap();

        let mut venv_worker = no_venv_worker.clone();
        venv_worker.python_exe = venv.join("bin/python");
        venv_worker.venv_dir = Some(venv.clone());

        let fp_isolated1 = venv_worker.launch_fingerprint(&req);
        fs::write(custom_sp.join("custom_mod.py"), "C = 5\n").unwrap();
        assert_eq!(
            fp_isolated1,
            venv_worker.launch_fingerprint(&req),
            "isolated venv must ignore user-site edits"
        );

        fs::write(
            venv.join("pyvenv.cfg"),
            format!(
                "home = {}\ninclude-system-site-packages = true\n",
                fake_sys_bin.display()
            ),
        )
        .unwrap();
        let fp_sys1 = venv_worker.launch_fingerprint(&req);
        assert!(!rewind_core::hash::is_uncacheable_inputs_hash(&fp_sys1));
        fs::write(custom_sp.join("custom_mod.py"), "C = 6\n").unwrap();
        let fp_sys2 = venv_worker.launch_fingerprint(&req);
        assert_ne!(fp_sys1, fp_sys2);

        // 4. Unreadable user-site marks launch_fingerprint uncacheable.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&custom_sp, fs::Permissions::from_mode(0o000)).unwrap();
            if fs::read_dir(&custom_sp).is_err() {
                assert!(rewind_core::hash::is_uncacheable_inputs_hash(
                    &no_venv_worker.launch_fingerprint(&req)
                ));
                assert!(rewind_core::hash::is_uncacheable_inputs_hash(
                    &venv_worker.launch_fingerprint(&req)
                ));
            }
            let _ = fs::set_permissions(&custom_sp, fs::Permissions::from_mode(0o755));
        }
    }

    #[test]
    fn w_rust_04_pythonpath_package_data_invalidates_fingerprint_and_respects_caps() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvVarGuard::new(&["PYTHONPATH"]);
        env::remove_var("PYTHONPATH");

        let ws = TempDirGuard::new("w_rust_04_pp_data");
        let app = ws.path.join("app");
        let ext = ws.path.join("ext");
        for d in [
            app.clone(),
            ext.join("pkg/data"),
            ext.join("venv/lib"),
            ext.join(".tox/py312"),
            ext.join(".mypy_cache/x"),
            ext.join(".ruff_cache/x"),
            ext.join(".hypothesis/x"),
            ext.join("node_modules/pkg"),
            ext.join("pkg/__pycache__"),
            ext.join("target/debug"),
        ] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(ext.join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        fs::write(
            ext.join("target/CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();
        fs::write(ext.join("pkg/__init__.py"), "V = 1\n").unwrap();
        let data_json = ext.join("pkg/data/schema.json");
        let data_yaml = ext.join("pkg/data/cfg.yaml");
        fs::write(&data_json, "{\"v\":1}\n").unwrap();
        fs::write(&data_yaml, "mode: a\n").unwrap();
        fs::write(ext.join("venv/lib/x.json"), "v1").unwrap();
        fs::write(ext.join(".tox/py312/x.json"), "t1").unwrap();
        fs::write(ext.join(".mypy_cache/x/x.json"), "m1").unwrap();
        fs::write(ext.join(".ruff_cache/x/x.json"), "r1").unwrap();
        fs::write(ext.join(".hypothesis/x/x.json"), "h1").unwrap();
        fs::write(ext.join("node_modules/pkg/x.json"), "n1").unwrap();
        fs::write(ext.join("pkg/__pycache__/x.pyc"), b"p1").unwrap();
        fs::write(ext.join("target/debug/out.json"), "c1").unwrap();

        let mut worker = sample_worker(vec![app.clone(), ext.clone()]);
        worker.project_root = app;
        let req = sample_req();

        let fp1 = worker.launch_fingerprint(&req);
        assert!(!rewind_core::hash::is_uncacheable_inputs_hash(&fp1));

        // Ignored dirs and .DS_Store inside PYTHONPATH dir do not invalidate launch_fingerprint.
        fs::write(ext.join("venv/lib/x.json"), "v2").unwrap();
        fs::write(ext.join(".tox/py312/x.json"), "t2").unwrap();
        fs::write(ext.join(".mypy_cache/x/x.json"), "m2").unwrap();
        fs::write(ext.join(".ruff_cache/x/x.json"), "r2").unwrap();
        fs::write(ext.join(".hypothesis/x/x.json"), "h2").unwrap();
        fs::write(ext.join("node_modules/pkg/x.json"), "n2").unwrap();
        fs::write(ext.join("pkg/__pycache__/x.pyc"), b"p2").unwrap();
        fs::write(ext.join("target/debug/out.json"), "c2").unwrap();
        fs::write(ext.join(".DS_Store"), b"junk").unwrap();
        assert_eq!(fp1, worker.launch_fingerprint(&req));

        // Mutating package data files on PYTHONPATH invalidates launch_fingerprint.
        fs::write(&data_json, "{\"v\":2}\n").unwrap();
        let fp2 = worker.launch_fingerprint(&req);
        assert_ne!(fp1, fp2);

        fs::write(&data_yaml, "mode: b\n").unwrap();
        let fp3 = worker.launch_fingerprint(&req);
        assert_ne!(fp2, fp3);

        // Symlinked data file inside PYTHONPATH dir also invalidates launch_fingerprint.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let real_data = ws.path.join("real_data.txt");
            fs::write(&real_data, "data-v1").unwrap();
            symlink(&real_data, ext.join("pkg/data/linked.txt")).unwrap();
            let fp_link1 = worker.launch_fingerprint(&req);
            fs::write(&real_data, "data-v2").unwrap();
            let fp_link2 = worker.launch_fingerprint(&req);
            assert_ne!(fp_link1, fp_link2);
        }

        // Count cap marks PYTHONPATH digest uncacheable.
        let capped = pythonpath_sources_digest_with_cap(
            &worker,
            1,
            rewind_core::hash::MAX_PYTHON_PROJECT_DATA_BYTES,
        );
        assert!(capped.uncacheable);

        // Sparse oversized data file exceeding size cap marks launch_fingerprint uncacheable without reading.
        let huge = fs::File::create(ext.join("pkg/data/huge.bin")).unwrap();
        huge.set_len(rewind_core::hash::MAX_PYTHON_PROJECT_DATA_BYTES + 1)
            .unwrap();
        assert!(rewind_core::hash::is_uncacheable_inputs_hash(
            &worker.launch_fingerprint(&req)
        ));
    }

    #[test]
    fn x_rust_03_pythonpath_hashes_entries_inside_excluded_project_dirs() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvVarGuard::new(&["PYTHONPATH"]);
        env::remove_var("PYTHONPATH");

        let ws = TempDirGuard::new("x_rust_03_pp_excluded");
        let proj = ws.path.join("proj");
        let venv = proj.join(".venv");
        let venv_sp = venv.join("lib/python3.12/site-packages");
        let venv_custom = venv.join("custom_mods");
        let tox_extra = proj.join(".tox/extra");
        let tox_unreferenced = proj.join(".tox/unreferenced");
        let nm_extra = proj.join("node_modules/py_ext");
        let target_gen = proj.join("pkg/target/gen_data");
        let proj_src = proj.join("src");
        for d in [
            &venv_sp,
            &venv_custom,
            &tox_extra,
            &tox_unreferenced,
            &nm_extra,
            &target_gen,
            &proj_src,
        ] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(venv.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
        fs::write(proj.join("pkg/Cargo.toml"), "[package]\nname = \"p\"\n").unwrap();
        fs::write(
            proj.join("pkg/target/CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();
        fs::write(proj_src.join("in_proj.py"), "IN = 1\n").unwrap();
        fs::write(tox_extra.join("tox_mod.py"), "TOX = 1\n").unwrap();
        fs::write(tox_unreferenced.join("ign.py"), "IGN = 1\n").unwrap();
        fs::write(venv_custom.join("venv_mod.py"), "VC = 1\n").unwrap();
        fs::write(nm_extra.join("nm_mod.py"), "NM = 1\n").unwrap();
        fs::write(target_gen.join("data.json"), "{\"gen\":1}\n").unwrap();

        // Non-excluded `proj` and `proj/src` remain covered by `project_root` walk (empty PYTHONPATH digest).
        let mut base_worker = sample_worker(vec![proj.clone(), proj_src.clone()]);
        base_worker.project_root = proj.clone();
        base_worker.venv_dir = Some(venv.clone());
        assert_eq!(pythonpath_sources_digest(&base_worker).digest, "");

        let req = sample_req();
        let joined = env::join_paths([
            PathBuf::from(".tox/extra"),
            PathBuf::from(".venv/custom_mods"),
            PathBuf::from("node_modules/py_ext"),
            PathBuf::from("pkg/target/gen_data"),
        ])
        .unwrap();
        env::set_var("PYTHONPATH", &joined);

        let fp1 = base_worker.launch_fingerprint(&req);
        assert!(!rewind_core::hash::is_uncacheable_inputs_hash(&fp1));

        // Unreferenced `.tox` sibling remains ignored.
        fs::write(tox_unreferenced.join("ign.py"), "IGN = 2\n").unwrap();
        assert_eq!(fp1, base_worker.launch_fingerprint(&req));

        // Mutating `.tox/extra` on PYTHONPATH invalidates launch_fingerprint.
        fs::write(tox_extra.join("tox_mod.py"), "TOX = 2\n").unwrap();
        let fp2 = base_worker.launch_fingerprint(&req);
        assert_ne!(fp1, fp2);

        // Mutating `.venv/custom_mods` (outside site-packages) on PYTHONPATH invalidates launch_fingerprint.
        fs::write(venv_custom.join("venv_mod.py"), "VC = 2\n").unwrap();
        let fp3 = base_worker.launch_fingerprint(&req);
        assert_ne!(fp2, fp3);

        // Mutating `node_modules/py_ext` on PYTHONPATH invalidates launch_fingerprint.
        fs::write(nm_extra.join("nm_mod.py"), "NM = 2\n").unwrap();
        let fp4 = base_worker.launch_fingerprint(&req);
        assert_ne!(fp3, fp4);

        // Mutating Cargo `pkg/target/gen_data` on PYTHONPATH invalidates launch_fingerprint.
        fs::write(target_gen.join("data.json"), "{\"gen\":2}\n").unwrap();
        let fp5 = base_worker.launch_fingerprint(&req);
        assert_ne!(fp4, fp5);

        // Symlink inside project pointing into `.tox/extra` also invalidates when mutated.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let alias = proj.join("tox_alias");
            symlink(&tox_extra, &alias).unwrap();
            env::set_var("PYTHONPATH", &alias);
            let fp_sym1 = base_worker.launch_fingerprint(&req);
            fs::write(tox_extra.join("tox_mod.py"), "TOX = 3\n").unwrap();
            let fp_sym2 = base_worker.launch_fingerprint(&req);
            assert_ne!(fp_sym1, fp_sym2);
        }
    }

    #[test]
    fn y_rust_01_python_worker_launch_fingerprint_tracks_editable_package_data() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvVarGuard::new(&["PYTHONPATH", "PYTHONHOME"]);
        env::remove_var("PYTHONPATH");
        env::remove_var("PYTHONHOME");

        let ws = TempDirGuard::new("y_rust_01_editable_data");
        let proj = ws.path.join("proj");
        let venv = proj.join(".venv");
        let sp = venv.join("lib/python3.12/site-packages");
        let ext_pkg = ws.path.join("ext_pkg");
        fs::create_dir_all(&proj).unwrap();
        fs::create_dir_all(venv.join("bin")).unwrap();
        fs::create_dir_all(&sp).unwrap();
        fs::create_dir_all(ext_pkg.join("pkg/data")).unwrap();

        fs::write(venv.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
        fs::write(sp.join("ext_pkg.pth"), format!("{}\n", ext_pkg.display())).unwrap();
        fs::write(ext_pkg.join("pkg/__init__.py"), "VAL = 1\n").unwrap();
        let data_json = ext_pkg.join("pkg/data/value.json");
        fs::write(&data_json, "{\"v\":1}\n").unwrap();

        let mut worker = sample_worker(vec![proj.clone()]);
        worker.project_root = proj;
        worker.python_exe = venv.join("bin/python");
        worker.venv_dir = Some(venv);
        let req = sample_req();

        let fp1 = worker.launch_fingerprint(&req);
        assert!(!rewind_core::hash::is_uncacheable_inputs_hash(&fp1));

        fs::write(&data_json, "{\"v\":2}\n").unwrap();
        let fp2 = worker.launch_fingerprint(&req);
        assert_ne!(
            fp1, fp2,
            "mutating value.json inside editable .pth package must invalidate launch_fingerprint"
        );
    }

    #[test]
    fn y_rust_02_python_worker_launch_fingerprint_tracks_system_site_packages() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvVarGuard::new(&[
            "PYTHONPATH",
            "PYTHONUSERBASE",
            "PYTHONNOUSERSITE",
            "PYTHONHOME",
            "HOME",
        ]);
        env::remove_var("PYTHONPATH");
        env::remove_var("PYTHONUSERBASE");
        env::remove_var("PYTHONHOME");

        let ws = TempDirGuard::new("y_rust_02_system_site");
        let proj = ws.path.join("proj");
        let fake_home = ws.path.join("home");
        let sys_prefix = ws.path.join("sys_py");
        let sys_bin = sys_prefix.join("bin");
        let sys_sp = sys_prefix.join("lib/python3.12/site-packages");
        let home_prefix = ws.path.join("custom_pyhome");
        let home_sp = home_prefix.join("lib/python3.12/site-packages");
        for d in [&proj, &fake_home, &sys_bin, &sys_sp, &home_sp] {
            fs::create_dir_all(d).unwrap();
        }
        let sys_exe = sys_bin.join("python3");
        fs::write(&sys_exe, "#!/bin/sh\n").unwrap();
        let sys_mod = sys_sp.join("sysdep.py");
        fs::write(&sys_mod, "SYS = 1\n").unwrap();
        let home_mod = home_sp.join("homedep.py");
        fs::write(&home_mod, "HOME_SYS = 1\n").unwrap();

        env::set_var("HOME", &fake_home);
        // Disable user-site to prove system site-packages is tracked independently of user-site!
        env::set_var("PYTHONNOUSERSITE", "1");

        // 1. Without a venv: discovers system site-packages from python_exe prefix, even with PYTHONNOUSERSITE=1 and scrub_env.
        let mut no_venv_worker = sample_worker(vec![proj.clone()]);
        no_venv_worker.project_root = proj.clone();
        no_venv_worker.python_exe = sys_exe.clone();
        no_venv_worker.venv_dir = None;
        let req = sample_req();

        let fp1 = no_venv_worker.launch_fingerprint(&req);
        assert!(!rewind_core::hash::is_uncacheable_inputs_hash(&fp1));
        fs::write(&sys_mod, "SYS = 2\n").unwrap();
        let fp2 = no_venv_worker.launch_fingerprint(&req);
        assert_ne!(
            fp1, fp2,
            "mutating system site-packages without a venv must invalidate launch_fingerprint"
        );

        let mut scrub_req = req.clone();
        scrub_req.perturbations.scrub_env = true;
        let fp_scrub1 = no_venv_worker.launch_fingerprint(&scrub_req);
        assert!(!rewind_core::hash::is_uncacheable_inputs_hash(&fp_scrub1));
        fs::write(&sys_mod, "SYS = 3\n").unwrap();
        assert_ne!(
            fp_scrub1,
            no_venv_worker.launch_fingerprint(&scrub_req),
            "scrub_env without a venv must still track system site-packages"
        );

        // 2. PYTHONHOME overrides python_exe prefix when running without a venv.
        env::set_var("PYTHONHOME", &home_prefix);
        let fp_ph1 = no_venv_worker.launch_fingerprint(&req);
        assert!(!rewind_core::hash::is_uncacheable_inputs_hash(&fp_ph1));
        fs::write(&home_mod, "HOME_SYS = 2\n").unwrap();
        let fp_ph2 = no_venv_worker.launch_fingerprint(&req);
        assert_ne!(
            fp_ph1, fp_ph2,
            "mutating PYTHONHOME site-packages must invalidate launch_fingerprint"
        );
        env::remove_var("PYTHONHOME");

        // 3. Venv with `include-system-site-packages = true` tracks base system site-packages;
        //    `include-system-site-packages = false` ignores system site-packages.
        let venv = proj.join(".venv");
        let venv_sp = venv.join("lib/python3.12/site-packages");
        fs::create_dir_all(venv.join("bin")).unwrap();
        fs::create_dir_all(&venv_sp).unwrap();
        fs::write(venv_sp.join("vmod.py"), "V = 1\n").unwrap();
        fs::write(
            venv.join("pyvenv.cfg"),
            format!(
                "home = {}\ninclude-system-site-packages = false\n",
                sys_bin.display()
            ),
        )
        .unwrap();

        let mut venv_worker = no_venv_worker.clone();
        venv_worker.python_exe = venv.join("bin/python");
        venv_worker.venv_dir = Some(venv.clone());

        let fp_iso1 = venv_worker.launch_fingerprint(&req);
        fs::write(&sys_mod, "SYS = 4\n").unwrap();
        assert_eq!(
            fp_iso1,
            venv_worker.launch_fingerprint(&req),
            "isolated venv must ignore system site-packages edits"
        );

        fs::write(
            venv.join("pyvenv.cfg"),
            format!(
                "home = {}\ninclude-system-site-packages = true\n",
                sys_bin.display()
            ),
        )
        .unwrap();
        let fp_inc1 = venv_worker.launch_fingerprint(&req);
        assert!(!rewind_core::hash::is_uncacheable_inputs_hash(&fp_inc1));
        fs::write(&sys_mod, "SYS = 5\n").unwrap();
        let fp_inc2 = venv_worker.launch_fingerprint(&req);
        assert_ne!(
            fp_inc1, fp_inc2,
            "venv with include-system-site-packages=true must track base system site-packages"
        );

        // 4. Symlinked python_exe (e.g. /opt/bin/python3 -> /cellar/prefix/bin/python3) tracks target prefix.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link_bin = ws.path.join("link_bin");
            fs::create_dir_all(&link_bin).unwrap();
            let linked_exe = link_bin.join("python3");
            symlink(&sys_exe, &linked_exe).unwrap();
            let mut link_worker = no_venv_worker.clone();
            link_worker.python_exe = linked_exe;
            let fp_link1 = link_worker.launch_fingerprint(&req);
            fs::write(&sys_mod, "SYS = 6\n").unwrap();
            assert_ne!(
                fp_link1,
                link_worker.launch_fingerprint(&req),
                "symlinked python_exe must track canonical interpreter prefix site-packages"
            );
        }

        // 5. Unreadable system site-packages marks launch_fingerprint uncacheable.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&sys_sp, fs::Permissions::from_mode(0o000)).unwrap();
            if fs::read_dir(&sys_sp).is_err() {
                assert!(rewind_core::hash::is_uncacheable_inputs_hash(
                    &no_venv_worker.launch_fingerprint(&req)
                ));
                assert!(rewind_core::hash::is_uncacheable_inputs_hash(
                    &venv_worker.launch_fingerprint(&req)
                ));
            }
            let _ = fs::set_permissions(&sys_sp, fs::Permissions::from_mode(0o755));
        }
    }

    #[test]
    fn ab_rust_03_worker_tracks_pycache_py_sources_and_subdirs_while_ignoring_disposable_bytecode() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvVarGuard::new(&["PYTHONPATH"]);
        env::remove_var("PYTHONPATH");

        let ws = TempDirGuard::new("ab_rust_03_pycache");
        let app = ws.path.join("app");
        let ext = ws.path.join("ext");
        fs::create_dir_all(&app).unwrap();
        fs::create_dir_all(ext.join("pkg/__pycache__/subpkg")).unwrap();

        let py_in_cache = ext.join("pkg/__pycache__/mod.py");
        let py_in_sub = ext.join("pkg/__pycache__/subpkg/nested.py");
        let stale_pyc = ext.join("pkg/__pycache__/stale.cpython-312.pyc");
        let stale_pyo = ext.join("pkg/__pycache__/stale.cpython-312.pyo");
        fs::write(&py_in_cache, "M = 1\n").unwrap();
        fs::write(&py_in_sub, "N = 1\n").unwrap();
        fs::write(&stale_pyc, b"PYC-1").unwrap();
        fs::write(&stale_pyo, b"PYO-1").unwrap();

        let mut worker = sample_worker(vec![app.clone(), ext]);
        worker.project_root = app;
        let req = sample_req();

        let fp1 = worker.launch_fingerprint(&req);
        fs::write(&stale_pyc, b"PYC-2").unwrap();
        fs::write(&stale_pyo, b"PYO-2").unwrap();
        assert_eq!(fp1, worker.launch_fingerprint(&req));

        fs::write(&py_in_cache, "M = 2\n").unwrap();
        let fp2 = worker.launch_fingerprint(&req);
        assert_ne!(fp1, fp2);

        fs::write(&py_in_sub, "N = 2\n").unwrap();
        let fp3 = worker.launch_fingerprint(&req);
        assert_ne!(fp2, fp3);

        // `rewindpy_sources_digest` traverses `rewindpy/__pycache__/` for `.py` and subdirs, ignoring `.pyc`/`.pyo`.
        let rw_a = ws.path.join("rw_a");
        let rw_b = ws.path.join("rw_b");
        for (rw_root, mod_body, sub_body, pyc_body) in [
            (&rw_a, "R = 1\n", "S = 1\n", b"PYC-A".as_slice()),
            (&rw_b, "R = 1\n", "S = 1\n", b"PYC-B".as_slice()),
        ] {
            let pyc_dir = rw_root.join("rewindpy/__pycache__/sub");
            fs::create_dir_all(&pyc_dir).unwrap();
            fs::write(rw_root.join("rewindpy/__init__.py"), "INIT = 1\n").unwrap();
            fs::write(rw_root.join("rewindpy/__pycache__/helper.py"), mod_body).unwrap();
            fs::write(pyc_dir.join("nested.py"), sub_body).unwrap();
            fs::write(rw_root.join("rewindpy/__pycache__/cached.cpython-312.pyc"), pyc_body).unwrap();
            fs::write(rw_root.join("rewindpy/__pycache__/cached.cpython-312.pyo"), pyc_body).unwrap();
        }
        let rw_c = ws.path.join("rw_c");
        fs::create_dir_all(rw_c.join("rewindpy/__pycache__/sub")).unwrap();
        fs::write(rw_c.join("rewindpy/__init__.py"), "INIT = 1\n").unwrap();
        fs::write(rw_c.join("rewindpy/__pycache__/helper.py"), "R = 2\n").unwrap();
        fs::write(rw_c.join("rewindpy/__pycache__/sub/nested.py"), "S = 1\n").unwrap();

        let rw_d = ws.path.join("rw_d");
        fs::create_dir_all(rw_d.join("rewindpy/__pycache__/sub")).unwrap();
        fs::write(rw_d.join("rewindpy/__init__.py"), "INIT = 1\n").unwrap();
        fs::write(rw_d.join("rewindpy/__pycache__/helper.py"), "R = 1\n").unwrap();
        fs::write(rw_d.join("rewindpy/__pycache__/sub/nested.py"), "S = 2\n").unwrap();

        let digest_for = |root: PathBuf| {
            let mut w = sample_worker(vec![root.clone()]);
            w.project_root = root;
            w.venv_dir = None;
            rewindpy_sources_digest(&w)
                .split_once('=')
                .map(|(_, h)| h.to_string())
                .unwrap()
        };
        let d_a = digest_for(rw_a);
        let d_b = digest_for(rw_b);
        let d_c = digest_for(rw_c);
        let d_d = digest_for(rw_d);
        assert_eq!(d_a, d_b, "disposable .pyc/.pyo in rewindpy/__pycache__ must not change digest");
        assert_ne!(d_a, d_c, "editing .py directly inside rewindpy/__pycache__ must change digest");
        assert_ne!(d_a, d_d, "editing .py inside rewindpy/__pycache__/sub must change digest");
    }

    #[test]
    fn ac_rust_05_worker_pythonpath_target_scans_native_extensions() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvVarGuard::new(&["PYTHONPATH"]);
        env::remove_var("PYTHONPATH");

        let ws = TempDirGuard::new("ac_rust_05_worker_target_native");
        let app = ws.path.join("app");
        let ext = ws.path.join("ext");
        fs::create_dir_all(&app).unwrap();
        fs::create_dir_all(ext.join("target/debug")).unwrap();
        fs::write(ext.join("Cargo.toml"), "[package]\nname=\"n\"\n").unwrap();
        fs::write(
            ext.join("target/CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();
        let ext_so = ext.join("target/debug/_ext.so");
        fs::write(&ext_so, b"ELF-1").unwrap();

        let mut worker = sample_worker(vec![app.clone(), ext]);
        worker.project_root = app;
        let req = sample_req();

        let fp1 = worker.launch_fingerprint(&req);
        fs::write(&ext_so, b"ELF-2").unwrap();
        let fp2 = worker.launch_fingerprint(&req);
        assert_ne!(
            fp1, fp2,
            "mutating native .so inside target/ on PYTHONPATH must invalidate launch_fingerprint"
        );
    }

    #[test]
    fn ac_rust_06_07_08_worker_pythonpath_uses_lossless_paths_empty_dirs_and_exec_bits() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvVarGuard::new(&["PYTHONPATH"]);
        env::remove_var("PYTHONPATH");

        let ws = TempDirGuard::new("ac_rust_06_07_08_worker");
        let app = ws.path.join("app");
        let ext = ws.path.join("ext");
        fs::create_dir_all(&app).unwrap();
        fs::create_dir_all(ext.join("pkg/__pycache__")).unwrap();
        fs::write(ext.join("pkg/__init__.py"), "P = 1\n").unwrap();
        let stale_pyc = ext.join("pkg/__pycache__/ignored.cpython-312.pyc");
        fs::write(&stale_pyc, b"PYC-1").unwrap();

        let mut worker = sample_worker(vec![app.clone(), ext.clone()]);
        worker.project_root = app.clone();
        let req = sample_req();

        // AC-RUST-07: empty namespace package dirs invalidate, while disposable __pycache__ does not.
        let fp0 = worker.launch_fingerprint(&req);
        fs::write(&stale_pyc, b"PYC-2").unwrap();
        assert_eq!(fp0, worker.launch_fingerprint(&req));

        let empty_ns = ext.join("ns_pkg");
        fs::create_dir_all(&empty_ns).unwrap();
        let fp_ns = worker.launch_fingerprint(&req);
        assert_ne!(fp0, fp_ns, "adding empty namespace dir on PYTHONPATH must invalidate");

        let empty_pycache_ns = ext.join("pkg/__pycache__/empty_sub");
        fs::create_dir_all(&empty_pycache_ns).unwrap();
        let fp_sub = worker.launch_fingerprint(&req);
        assert_ne!(fp_ns, fp_sub, "adding empty subdir inside __pycache__ must invalidate");

        // AC-RUST-08: executable-bit changes on PYTHONPATH directory files and file entries invalidate.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let helper = ext.join("pkg/helper.sh");
            fs::write(&helper, "#!/bin/sh\necho hi\n").unwrap();
            fs::set_permissions(&helper, fs::Permissions::from_mode(0o644)).unwrap();
            let fp_noexec = worker.launch_fingerprint(&req);
            fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
            let fp_exec = worker.launch_fingerprint(&req);
            assert_ne!(
                fp_noexec, fp_exec,
                "toggling executable bit on file inside PYTHONPATH dir must invalidate"
            );

            let zip_entry = ws.path.join("bundle.zip");
            fs::write(&zip_entry, b"PK\x03\x04bundle").unwrap();
            fs::set_permissions(&zip_entry, fs::Permissions::from_mode(0o644)).unwrap();
            let mut file_worker = sample_worker(vec![app.clone(), zip_entry.clone()]);
            file_worker.project_root = app.clone();
            let fp_zip_noexec = file_worker.launch_fingerprint(&req);
            fs::set_permissions(&zip_entry, fs::Permissions::from_mode(0o755)).unwrap();
            let fp_zip_exec = file_worker.launch_fingerprint(&req);
            assert_ne!(
                fp_zip_noexec, fp_zip_exec,
                "toggling executable bit on PYTHONPATH file entry must invalidate"
            );

            // AC-RUST-06: non-UTF-8 paths on PYTHONPATH and inside PYTHONPATH trees never collide.
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt;
            let ext_ff = ws.path.join(OsStr::from_bytes(b"ext_\xff"));
            let ext_fe = ws.path.join(OsStr::from_bytes(b"ext_\xfe"));
            if fs::create_dir_all(&ext_ff).is_ok() && fs::create_dir_all(&ext_fe).is_ok() {
                fs::write(ext_ff.join("m.py"), "M = 1\n").unwrap();
                fs::write(ext_fe.join("m.py"), "M = 1\n").unwrap();
                let mut w_ff = sample_worker(vec![app.clone(), ext_ff]);
                w_ff.project_root = app.clone();
                let mut w_fe = sample_worker(vec![app.clone(), ext_fe]);
                w_fe.project_root = app.clone();
                assert_ne!(
                    w_ff.launch_fingerprint(&req),
                    w_fe.launch_fingerprint(&req),
                    "distinct non-UTF-8 PYTHONPATH roots must not collide"
                );
            }

            let raw_a = ext.join(OsStr::from_bytes(b"pkg/mod_\xff.py"));
            let raw_b = ext.join(OsStr::from_bytes(b"pkg/mod_\xfe.py"));
            if fs::write(&raw_a, "A = 1\n").is_ok() && fs::write(&raw_b, "B = 2\n").is_ok() {
                let fp_raw_1 = worker.launch_fingerprint(&req);
                fs::write(&raw_a, "B = 2\n").unwrap();
                fs::write(&raw_b, "A = 1\n").unwrap();
                let fp_raw_2 = worker.launch_fingerprint(&req);
                assert_ne!(
                    fp_raw_1, fp_raw_2,
                    "distinct non-UTF-8 relative paths inside PYTHONPATH tree must not collide"
                );
            }
        }
    }

    #[test]
    fn ad_rust_04_worker_fingerprint_tracks_nested_and_ambient_rewindpy_dirs() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvVarGuard::new(&["PYTHONPATH"]);
        env::remove_var("PYTHONPATH");

        let ws = TempDirGuard::new("ad_rust_04_worker_nested_rewindpy");
        let app = ws.path.join("app");
        let worker_pp = ws.path.join("worker_pp");
        let ambient_pp = ws.path.join("ambient_pp");
        fs::create_dir_all(&app).unwrap();
        fs::create_dir_all(worker_pp.join("rewindpy")).unwrap();
        fs::write(worker_pp.join("rewindpy/__init__.py"), "W = 1\n").unwrap();
        fs::create_dir_all(worker_pp.join("vendor/rewindpy")).unwrap();
        let nested_mod = worker_pp.join("vendor/rewindpy/plugin.py");
        fs::write(&nested_mod, "V = 1\n").unwrap();

        fs::create_dir_all(ambient_pp.join("rewindpy")).unwrap();
        let ambient_top_rw = ambient_pp.join("rewindpy/__init__.py");
        fs::write(&ambient_top_rw, "AMB = 1\n").unwrap();
        fs::create_dir_all(ambient_pp.join("vendor/rewindpy")).unwrap();
        let ambient_nested_rw = ambient_pp.join("vendor/rewindpy/mod.py");
        fs::write(&ambient_nested_rw, "AMB_NESTED = 1\n").unwrap();

        env::set_var("PYTHONPATH", &ambient_pp);
        let mut worker = sample_worker(vec![app.clone(), worker_pp]);
        worker.project_root = app;
        let req = sample_req();

        let fp0 = worker.launch_fingerprint(&req);
        // Editing nested `vendor/rewindpy/plugin.py` inside worker_pp invalidates fingerprint.
        fs::write(&nested_mod, "V = 2\n").unwrap();
        let fp1 = worker.launch_fingerprint(&req);
        assert_ne!(
            fp0, fp1,
            "mutating nested vendor/rewindpy inside PYTHONPATH must invalidate launch_fingerprint"
        );

        // Editing nested `vendor/rewindpy/mod.py` inside ambient PYTHONPATH invalidates fingerprint.
        fs::write(&ambient_nested_rw, "AMB_NESTED = 2\n").unwrap();
        let fp2 = worker.launch_fingerprint(&req);
        assert_ne!(
            fp1, fp2,
            "mutating nested vendor/rewindpy inside ambient PYTHONPATH must invalidate launch_fingerprint"
        );

        // Editing top-level `ambient_pp/rewindpy/__init__.py` (NOT covered by rewindpy_sources_digest)
        // also invalidates fingerprint.
        fs::write(&ambient_top_rw, "AMB = 2\n").unwrap();
        let fp3 = worker.launch_fingerprint(&req);
        assert_ne!(
            fp2, fp3,
            "mutating uncovered top-level rewindpy in ambient PYTHONPATH must invalidate launch_fingerprint"
        );
    }

    #[test]
    fn ae_rust_04_rewindpy_package_resources_invalidate_launch_fingerprint_and_respect_cap() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvVarGuard::new(&["PYTHONPATH"]);
        env::remove_var("PYTHONPATH");

        let ws = TempDirGuard::new("ae_rust_04_rewindpy_resources");
        let app = ws.path.join("app");
        let worker_pp = ws.path.join("worker_pp");
        let rw_dir = worker_pp.join("rewindpy");
        fs::create_dir_all(&app).unwrap();
        fs::create_dir_all(rw_dir.join("data")).unwrap();
        fs::create_dir_all(rw_dir.join("__pycache__")).unwrap();
        fs::write(rw_dir.join("__init__.py"), "W = 1\n").unwrap();
        let cfg_path = rw_dir.join("config.json");
        fs::write(&cfg_path, r#"{"mode": "a"}"#).unwrap();
        let nested_data = rw_dir.join("data/rules.yaml");
        fs::write(&nested_data, "timeout: 1\n").unwrap();
        let stale_pyc = rw_dir.join("__pycache__/stale.cpython-312.pyc");
        fs::write(&stale_pyc, b"PYC-1").unwrap();

        let mut worker = sample_worker(vec![app.clone(), worker_pp]);
        worker.project_root = app;
        let req = sample_req();

        let fp0 = worker.launch_fingerprint(&req);
        assert!(!rewind_core::hash::is_uncacheable_inputs_hash(&fp0));

        // Disposable bytecode in `rewindpy/__pycache__` stays ignored.
        fs::write(&stale_pyc, b"PYC-2").unwrap();
        assert_eq!(fp0, worker.launch_fingerprint(&req));

        // In-place edit to `rewindpy/config.json` invalidates `launch_fingerprint` (not masked by memoization).
        fs::write(&cfg_path, r#"{"mode": "b"}"#).unwrap();
        let fp1 = worker.launch_fingerprint(&req);
        assert_ne!(
            fp0, fp1,
            "editing rewindpy/config.json in place must invalidate launch_fingerprint"
        );

        // In-place edit to nested resource `rewindpy/data/rules.yaml` also invalidates `launch_fingerprint`.
        fs::write(&nested_data, "timeout: 2\n").unwrap();
        let fp2 = worker.launch_fingerprint(&req);
        assert_ne!(
            fp1, fp2,
            "editing nested rewindpy/data/rules.yaml must invalidate launch_fingerprint"
        );

        // Empty resource subdirectory inside `rewindpy/` invalidates `launch_fingerprint`.
        fs::create_dir_all(rw_dir.join("empty_assets")).unwrap();
        let fp3 = worker.launch_fingerprint(&req);
        assert_ne!(
            fp2, fp3,
            "adding empty subdir inside rewindpy must invalidate launch_fingerprint"
        );

        // Bounded tree walker flags `uncacheable` when package data files exceed the cap.
        let capped = rewindpy_sources_digest_with_cap(&worker, 1, 1024 * 1024);
        assert!(
            capped.uncacheable,
            "exceeding bounded resource file cap inside rewindpy must mark uncacheable"
        );
    }

    #[test]
    fn af_rust_04_worker_launch_fingerprint_tracks_external_script_import_dir_and_caps() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvVarGuard::new(&["PYTHONPATH"]);
        env::remove_var("PYTHONPATH");

        let ws = TempDirGuard::new("af_rust_04_script_dir");
        let app = ws.path.join("app");
        let ext_dir = ws.path.join("outside_scripts");
        let ext_pkg = ext_dir.join("helpers");
        fs::create_dir_all(&app).unwrap();
        fs::create_dir_all(&ext_pkg).unwrap();

        let script = ext_dir.join("run_job.py");
        let sibling_mod = ext_dir.join("sibling_mod.py");
        let data_file = ext_pkg.join("cfg.json");
        fs::write(&script, "import sibling_mod\n").unwrap();
        fs::write(&sibling_mod, "V = 1\n").unwrap();
        fs::write(&data_file, "{\"v\":1}\n").unwrap();

        let mut worker = sample_worker(vec![app.clone()]);
        worker.project_root = app;
        let mut req = sample_req();
        req.target = script.to_string_lossy().into_owned();
        req.target_kind = "script".to_string();

        let fp0 = worker.launch_fingerprint(&req);
        assert!(!rewind_core::hash::is_uncacheable_inputs_hash(&fp0));

        // 1. Mutating sibling helper module in `script.parent()` alters `launch_fingerprint`.
        fs::write(&sibling_mod, "V = 2\n").unwrap();
        let fp1 = worker.launch_fingerprint(&req);
        assert_ne!(fp0, fp1);

        // 2. Mutating package data in `script.parent()` alters `launch_fingerprint`.
        fs::write(&data_file, "{\"v\":2}\n").unwrap();
        let fp2 = worker.launch_fingerprint(&req);
        assert_ne!(fp1, fp2);

        // 3. Exceeding data cap in `script.parent()` marks `uncacheable`.
        fs::write(ext_pkg.join("extra.txt"), "x").unwrap();
        let capped = script_import_dir_digest_with_cap(&worker, &req, 1, 1024 * 1024);
        assert!(capped.uncacheable);

        // 4. Unreadable file inside `script.parent()` marks `launch_fingerprint` uncacheable.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&sibling_mod, fs::Permissions::from_mode(0o000)).unwrap();
            if fs::read(&sibling_mod).is_err() {
                let fp_locked = worker.launch_fingerprint(&req);
                assert!(rewind_core::hash::is_uncacheable_inputs_hash(&fp_locked));
            }
            fs::set_permissions(&sibling_mod, fs::Permissions::from_mode(0o644)).unwrap();
        }
    }
}
