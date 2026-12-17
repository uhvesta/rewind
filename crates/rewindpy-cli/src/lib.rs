pub mod project;
pub mod worker;

use anyhow::{Context, Result};
use clap::Args;
use project::{
    classify_target_kind, classify_target_kind_args, discover_project_in_with_runner,
    extract_target_token, resolve_target_tokens_for_project, PreemptOn, RunnerMode,
};
use rewind_cli_common::cli::{CheckArgs, CliStrategy};
use rewind_cli_common::commands::{CliBackend, ExistingRunContext, ResolvedRunContext};
use rewind_core::hash::{
    hash_python_inputs_with_workspace, is_uncacheable_inputs_hash, UNCACHEABLE_INPUTS_HASH_PREFIX,
};
use rewind_core::runner::WorkerAdapter;
use rewind_core::schema::{
    RunRecord, RuntimeKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
};
use std::path::{Path, PathBuf};
use worker::PythonWorker;

fn fold_clock_epoch_ms_into_inputs_hash(inputs_hash: String, clock_epoch_ms: Option<i64>) -> String {
    let Some(epoch_ms) = clock_epoch_ms else {
        return inputs_hash;
    };
    let uncacheable = is_uncacheable_inputs_hash(&inputs_hash);
    let mut material = Vec::with_capacity(inputs_hash.len() + 24);
    material.extend_from_slice(inputs_hash.as_bytes());
    material.extend_from_slice(b"\0clock_epoch_ms:");
    material.extend_from_slice(&epoch_ms.to_le_bytes());
    let digest = format!("sha256:{}", rewind_core::hash::sha256_hex(&material));
    if uncacheable {
        format!("{UNCACHEABLE_INPUTS_HASH_PREFIX}{digest}")
    } else {
        digest
    }
}

fn mark_inputs_hash_uncacheable_if(inputs_hash: String, uncacheable: bool) -> String {
    if uncacheable && !is_uncacheable_inputs_hash(&inputs_hash) {
        format!("{UNCACHEABLE_INPUTS_HASH_PREFIX}{inputs_hash}")
    } else {
        inputs_hash
    }
}

fn append_script_import_input_root(
    base_roots: &[PathBuf],
    project_root: &Path,
    target: &str,
    target_kind: &str,
) -> (Vec<PathBuf>, bool) {
    let mut roots = base_roots.to_vec();
    let mut uncacheable = false;
    match project::resolve_external_script_import_dir(project_root, target, target_kind) {
        project::ExternalScriptImportDir::Dir(dir) => {
            if !roots.iter().any(|existing| existing == &dir) {
                roots.push(dir);
            }
        }
        project::ExternalScriptImportDir::Uncacheable => {
            uncacheable = true;
        }
        project::ExternalScriptImportDir::None => {}
    }
    (roots, uncacheable)
}

#[derive(Clone, Debug, Args)]
pub struct PythonCliExtra {
    /// Explicit path to a Python interpreter executable.
    #[arg(long, global = true, value_name = "PATH")]
    pub python: Option<PathBuf>,

    /// Explicit path to a Python virtualenv directory (e.g. `.venv` or `/path/to/venv`).
    #[arg(long, global = true, value_name = "PATH")]
    pub venv: Option<PathBuf>,

    #[arg(long, global = true, value_enum, default_value_t = RunnerMode::Auto)]
    pub runner: RunnerMode,

    #[arg(long, global = true, value_enum)]
    pub preempt_on: Option<PreemptOn>,
}

impl Default for PythonCliExtra {
    fn default() -> Self {
        Self {
            python: None,
            venv: None,
            runner: RunnerMode::Auto,
            preempt_on: None,
        }
    }
}

/// Wave 2C opt-in runtime controls forwarded to `PythonWorker`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PythonRuntimeOptions {
    pub use_stacklets: bool,
    pub target_bci_set: Vec<String>,
    pub surgical: bool,
}

impl PythonRuntimeOptions {
    /// Resolve opt-in stacklet / surgical / target-BCI controls from environment variables.
    pub fn from_env() -> Self {
        let use_stacklets = std::env::var("REWIND_USE_STACKLETS")
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
        let target_bci_set = std::env::var("REWIND_TARGET_BCI_SET")
            .ok()
            .map(|raw| {
                raw.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let surgical = std::env::var("REWIND_SURGICAL")
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
            || std::env::var("REWIND_STRATEGY")
                .ok()
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("surgical"));
        Self {
            use_stacklets,
            target_bci_set,
            surgical,
        }
    }

    /// Merge CLI `CheckArgs` surgical strategy and `--target-bci-set` options on top of env defaults.
    pub fn for_check_args(args: &CheckArgs) -> Self {
        let mut opts = Self::from_env();
        if args.strategy == CliStrategy::Surgical {
            opts.surgical = true;
        }
        if let Some(ref raw) = args.perturbations.target_bci_set {
            for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                if !opts.target_bci_set.iter().any(|existing| existing == part) {
                    opts.target_bci_set.push(part.to_string());
                }
            }
        }
        opts
    }
}

fn join_target_args(args: &[String]) -> String {
    if let [only] = args {
        return only.clone();
    }
    args.iter()
        .map(|arg| {
            if arg.is_empty()
                || arg.contains(char::is_whitespace)
                || arg.contains(['\'', '"', '\\'])
            {
                format!("'{}'", arg.replace('\'', "'\\''"))
            } else {
                arg.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn resolve_preempt_on(cli: Option<PreemptOn>, pyproject_preempt_on: Option<&str>) -> String {
    match cli {
        Some(mode) => mode.as_str().to_string(),
        None => pyproject_preempt_on
            .map(str::to_string)
            .unwrap_or_else(|| PreemptOn::SharedOp.as_str().to_string()),
    }
}

pub fn extract_recorded_project_root(command: &[String]) -> Option<PathBuf> {
    let (inner, _) = rewind_core::runner::strip_netns_command_wrapper(command);
    let mut iter = inner.iter();
    while let Some(arg) = iter.next() {
        let raw = if arg == "--project-root" {
            iter.next().map(String::as_str)
        } else {
            arg.strip_prefix("--project-root=")
        };
        if let Some(val) = raw.map(str::trim).filter(|s| !s.is_empty()) {
            let path = PathBuf::from(val);
            if path.is_dir() {
                return Some(path);
            }
        }
    }
    None
}

pub fn extract_recorded_python(command: &[String], project_root: Option<&Path>) -> Option<PathBuf> {
    let (inner, _) = rewind_core::runner::strip_netns_command_wrapper(command);
    let cmd0 = inner.first().map(|s| s.trim()).filter(|s| !s.is_empty())?;
    let p = PathBuf::from(cmd0);
    if p.is_file() {
        return Some(p);
    }
    if p.is_relative() {
        if let Some(root) = project_root {
            let joined = root.join(&p);
            if joined.is_file() {
                return Some(joined);
            }
        }
    }
    None
}

fn normalized_python_timezone_for_hash<'a>(
    raw_tz: &'a str,
    perturbations: &rewind_core::schema::PerturbationConfig,
    seed: u64,
) -> &'a str {
    let trimmed = raw_tz.trim();
    if trimmed.is_empty() {
        return DEFAULT_TIMEZONE;
    }
    if perturbations.tz_chaos
        && trimmed == rewind_core::prng::perturbation_caps::chaos_timezone_for_seed(seed)
    {
        return DEFAULT_TIMEZONE;
    }
    if perturbations.clock_epoch == Some(rewind_core::schema::ClockEpoch::Dst)
        && trimmed == rewind_core::prng::perturbation_caps::DST_TIMEZONE
    {
        return DEFAULT_TIMEZONE;
    }
    trimmed
}

fn normalized_python_locale_for_hash<'a>(
    raw_locale: &'a str,
    perturbations: &rewind_core::schema::PerturbationConfig,
    seed: u64,
) -> &'a str {
    let trimmed = raw_locale.trim();
    if trimmed.is_empty() {
        return DEFAULT_LOCALE;
    }
    if perturbations.locale_chaos
        && trimmed == rewind_core::prng::perturbation_caps::chaos_locale_for_seed(seed)
    {
        return DEFAULT_LOCALE;
    }
    trimmed
}

pub struct PythonBackend {
    pub extra: PythonCliExtra,
}

impl CliBackend for PythonBackend {
    fn tool_name(&self) -> &'static str {
        "rewindpy"
    }

    fn resolve_for_check(
        &self,
        args: &CheckArgs,
        timeout_virtual_ns: u64,
    ) -> Result<ResolvedRunContext> {
        let cwd = std::env::current_dir()?;
        self.resolve_for_check_in(args, timeout_virtual_ns, &cwd)
    }

    fn resolve_for_existing(
        &self,
        record: &RunRecord,
    ) -> Result<(Box<dyn WorkerAdapter>, String, String)> {
        let ctx = self.resolve_for_existing_detailed(record)?;
        Ok((ctx.adapter, ctx.target_kind, ctx.preempt_on))
    }

    fn resolve_for_existing_detailed(&self, record: &RunRecord) -> Result<ExistingRunContext> {
        let recorded_project_root = extract_recorded_project_root(&record.command);
        let recorded_python = if self.extra.python.is_none() && self.extra.venv.is_none() {
            extract_recorded_python(&record.command, recorded_project_root.as_deref())
        } else {
            None
        };
        let effective_python = self.extra.python.as_deref().or(recorded_python.as_deref());
        let effective_runner = if self.extra.runner != RunnerMode::Auto {
            self.extra.runner
        } else {
            match record.target_kind() {
                Some("pytest") => RunnerMode::Pytest,
                Some("unittest") => RunnerMode::Unittest,
                Some("script") => RunnerMode::Script,
                _ => RunnerMode::Auto,
            }
        };
        let proj = match recorded_project_root.as_deref() {
            Some(root) => discover_project_in_with_runner(
                root,
                effective_python,
                self.extra.venv.as_deref(),
                Some(&record.target),
                effective_runner,
            )?,
            None => {
                let cwd = std::env::current_dir()
                    .context("failed to determine current working directory")?;
                discover_project_in_with_runner(
                    &cwd,
                    effective_python,
                    self.extra.venv.as_deref(),
                    Some(&record.target),
                    effective_runner,
                )?
            }
        };
        let project_root = recorded_project_root.unwrap_or(proj.project_root);

        let target_kind = if self.extra.runner == RunnerMode::Auto {
            record.target_kind().map(|s| s.to_string()).unwrap_or_else(|| {
                classify_target_kind(
                    self.extra.runner,
                    &proj.tool_config,
                    &project_root,
                    &record.target,
                )
            })
        } else {
            classify_target_kind(
                self.extra.runner,
                &proj.tool_config,
                &project_root,
                &record.target,
            )
        };
        let preempt_on = match self.extra.preempt_on {
            Some(mode) => mode.as_str().to_string(),
            None => record.preempt_on().map(|s| s.to_string()).unwrap_or_else(|| {
                resolve_preempt_on(None, proj.tool_config.preempt_on.as_deref())
            }),
        };

        let runtime_opts = PythonRuntimeOptions::from_env();
        let effective_vcpus = if record.virtual_cpus == 0 {
            DEFAULT_VIRTUAL_CPUS
        } else {
            record.virtual_cpus
        };
        let effective_tz = normalized_python_timezone_for_hash(
            &record.timezone,
            &record.perturbations,
            record.seed,
        );
        let effective_locale = normalized_python_locale_for_hash(
            &record.locale,
            &record.perturbations,
            record.seed,
        );
        let (input_roots, script_import_uncacheable) = append_script_import_input_root(
            &proj.workspace_input_roots,
            &project_root,
            &record.target,
            &target_kind,
        );
        let recomputed_inputs_hash = hash_python_inputs_with_workspace(
            &project_root,
            &input_roots,
            &proj.python_version,
            &record.target,
            record.max_steps,
            record.timeout_virtual_ns,
            &[target_kind.clone(), preempt_on.clone()],
            effective_vcpus,
            effective_tz,
            effective_locale,
            &record.perturbations,
        )
        .ok()
        .map(|h| fold_clock_epoch_ms_into_inputs_hash(h, record.perturbations.clock_epoch_ms))
        .map(|h| mark_inputs_hash_uncacheable_if(h, script_import_uncacheable));

        let adapter = PythonWorker {
            python_exe: proj.python_exe,
            venv_dir: proj.venv_dir,
            project_root,
            has_rewindpy: proj.has_rewindpy,
            pythonpath_entries: proj.pythonpath_entries,
            use_stacklets: runtime_opts.use_stacklets,
            target_bci_set: runtime_opts.target_bci_set,
            surgical: runtime_opts.surgical,
        };

        Ok(ExistingRunContext {
            adapter: Box::new(adapter),
            target_kind,
            preempt_on,
            inputs_hash: recomputed_inputs_hash,
            runtime_version: Some(proj.python_version),
        })
    }
}

impl PythonBackend {
    fn resolve_for_check_in(
        &self,
        args: &CheckArgs,
        timeout_virtual_ns: u64,
        start_dir: &Path,
    ) -> Result<ResolvedRunContext> {
        let hint = extract_target_token(&args.target)
            .or_else(|| args.target.first().map(|s| s.as_str()));
        let proj = discover_project_in_with_runner(
            start_dir,
            self.extra.python.as_deref(),
            self.extra.venv.as_deref(),
            hint,
            self.extra.runner,
        )?;

        let (target, target_kind) = if args.target.is_empty() {
            let target = proj
                .tool_config
                .target
                .clone()
                .unwrap_or_else(|| ".".to_string());
            let target_kind = classify_target_kind(
                self.extra.runner,
                &proj.tool_config,
                &proj.project_root,
                &target,
            );
            (target, target_kind)
        } else {
            let resolved_tokens =
                resolve_target_tokens_for_project(&proj.project_root, start_dir, &args.target);
            let target_kind = classify_target_kind_args(
                self.extra.runner,
                &proj.tool_config,
                &proj.project_root,
                &resolved_tokens,
            );
            (join_target_args(&resolved_tokens), target_kind)
        };

        let preempt_on = resolve_preempt_on(
            self.extra.preempt_on,
            proj.tool_config.preempt_on.as_deref(),
        );

        let mut perturbations = args.try_resolved_perturbations()?;
        rewind_core::prng::perturbation_caps::enforce_runtime_capabilities(
            &mut perturbations,
            RuntimeKind::Python,
            args.all_deterministic,
        )?;
        let (input_roots, script_import_uncacheable) = append_script_import_input_root(
            &proj.workspace_input_roots,
            &proj.project_root,
            &target,
            &target_kind,
        );
        let inputs_hash = mark_inputs_hash_uncacheable_if(
            fold_clock_epoch_ms_into_inputs_hash(
                hash_python_inputs_with_workspace(
                    &proj.project_root,
                    &input_roots,
                    &proj.python_version,
                    &target,
                    args.max_steps,
                    timeout_virtual_ns,
                    &[target_kind.clone(), preempt_on.clone()],
                    DEFAULT_VIRTUAL_CPUS,
                    DEFAULT_TIMEZONE,
                    DEFAULT_LOCALE,
                    &perturbations,
                )?,
                perturbations.clock_epoch_ms,
            ),
            script_import_uncacheable,
        );

        let runtime_opts = PythonRuntimeOptions::for_check_args(args);
        let adapter = PythonWorker {
            python_exe: proj.python_exe,
            venv_dir: proj.venv_dir,
            project_root: proj.project_root,
            has_rewindpy: proj.has_rewindpy,
            pythonpath_entries: proj.pythonpath_entries,
            use_stacklets: runtime_opts.use_stacklets,
            target_bci_set: runtime_opts.target_bci_set,
            surgical: runtime_opts.surgical,
        };

        Ok(ResolvedRunContext {
            runtime: RuntimeKind::Python,
            runtime_version: proj.python_version,
            target,
            target_kind,
            preempt_on,
            inputs_hash,
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
            perturbations,
            adapter: Box::new(adapter),
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn preserves_node_ids_and_quotes() {
        let id = "tests/test_a.py::test_f[a b]";
        assert_eq!(super::join_target_args(&[id.into()]), id);
        assert_eq!(
            super::join_target_args(&[id.into(), "-k".into(), "it's".into()]),
            format!("'{id}' -k 'it'\\''s'")
        );
    }

    use super::*;
    use clap::Parser;

    #[derive(Debug, Parser)]
    struct Wrap {
        #[command(flatten)]
        extra: PythonCliExtra,
    }

    #[test]
    fn preempt_on_defaults_to_shared_op_and_explicit_overrides_pyproject() {
        let def = PythonCliExtra::default();
        assert_eq!(def.preempt_on, None);

        let parsed_default = Wrap::try_parse_from(["rewindpy"]).unwrap();
        assert_eq!(parsed_default.extra.preempt_on, None);
        assert_eq!(
            resolve_preempt_on(parsed_default.extra.preempt_on, None),
            "shared-op"
        );
        assert_eq!(
            resolve_preempt_on(parsed_default.extra.preempt_on, Some("line")),
            "line"
        );
        assert_eq!(
            resolve_preempt_on(parsed_default.extra.preempt_on, Some("instruction")),
            "instruction"
        );

        let parsed_line = Wrap::try_parse_from(["rewindpy", "--preempt-on", "line"]).unwrap();
        assert_eq!(parsed_line.extra.preempt_on, Some(PreemptOn::Line));
        assert_eq!(
            resolve_preempt_on(parsed_line.extra.preempt_on, Some("instruction")),
            "line"
        );

        let parsed_instr =
            Wrap::try_parse_from(["rewindpy", "--preempt-on", "instruction"]).unwrap();
        assert_eq!(parsed_instr.extra.preempt_on, Some(PreemptOn::Instruction));
        assert_eq!(
            resolve_preempt_on(parsed_instr.extra.preempt_on, Some("line")),
            "instruction"
        );

        let parsed_shared =
            Wrap::try_parse_from(["rewindpy", "--preempt-on", "shared-op"]).unwrap();
        assert_eq!(parsed_shared.extra.preempt_on, Some(PreemptOn::SharedOp));
        assert_eq!(
            resolve_preempt_on(parsed_shared.extra.preempt_on, Some("instruction")),
            "shared-op"
        );
        let parsed_alias = Wrap::try_parse_from(["rewindpy", "--preempt-on", "shared_op"]).unwrap();
        assert_eq!(parsed_alias.extra.preempt_on, Some(PreemptOn::SharedOp));
        assert_eq!(
            resolve_preempt_on(parsed_alias.extra.preempt_on, Some("instruction")),
            "shared-op"
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolve_for_existing_respects_pyproject_preempt_on_and_allows_cli_override() {
        use rewind_core::schema::{
            PerturbationConfig, RunStatus, StrategyKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE,
            DEFAULT_VIRTUAL_CPUS,
        };
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "rewindpy_existing_preempt_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("tests")).unwrap();
        std::fs::write(
            dir.join("pyproject.toml"),
            "[tool.rewindpy]\npreempt_on = \"line\"\n",
        )
        .unwrap();
        let test_file = dir.join("tests/test_a.py");
        std::fs::write(&test_file, "def test_x(): pass\n").unwrap();

        let fake_py = dir.join("fake_python.sh");
        std::fs::write(&fake_py, "#!/bin/sh\necho '3.12.0'\necho '1'\n").unwrap();
        let mut perms = std::fs::metadata(&fake_py).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_py, perms).unwrap();

        let record = RunRecord {
            format_version: 1,
            run_id: "rec001".to_string(),
            runtime: RuntimeKind::Python,
            runtime_version: "3.12.0".to_string(),
            target: format!("{}::test_x", test_file.display()),
            command: Vec::new(),
            inputs_hash: "sha256:00".to_string(),
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: 100,
            timeout_virtual_ns: 1_000_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status: RunStatus::Pass,
            exit_code: 0,
            steps: 1,
            virtual_time_ns: 0,
            event_count: 1,
            event_hash: "sha256:11".to_string(),
            failure: None,
            started_at_utc: "2026-12-10T00:00:00Z".to_string(),
            duration_ms: 1,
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
        };

        let backend_default = PythonBackend {
            extra: PythonCliExtra {
                python: Some(fake_py.clone()),
                ..PythonCliExtra::default()
            },
        };
        let (_adapter, target_kind, preempt_on) =
            backend_default.resolve_for_existing(&record).unwrap();
        assert_eq!(target_kind, "pytest");
        assert_eq!(preempt_on, "line");

        let backend_override = PythonBackend {
            extra: PythonCliExtra {
                python: Some(fake_py.clone()),
                preempt_on: Some(PreemptOn::Instruction),
                ..PythonCliExtra::default()
            },
        };
        let (_adapter, _target_kind, preempt_override) =
            backend_override.resolve_for_existing(&record).unwrap();
        assert_eq!(preempt_override, "instruction");

        let mut recorded_instruction = record.clone();
        recorded_instruction.set_preempt_on(Some("instruction".to_string()));
        let (_adapter, _target_kind, kept_recorded) =
            backend_default.resolve_for_existing(&recorded_instruction).unwrap();
        assert_eq!(kept_recorded, "instruction");

        let backend_shared_override = PythonBackend {
            extra: PythonCliExtra {
                python: Some(fake_py),
                preempt_on: Some(PreemptOn::SharedOp),
                ..PythonCliExtra::default()
            },
        };
        let (_adapter, _target_kind, shared_override) =
            backend_shared_override.resolve_for_existing(&recorded_instruction).unwrap();
        assert_eq!(shared_override, "shared-op");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[derive(Debug, Parser)]
    struct WrapCheck {
        #[command(flatten)]
        check: CheckArgs,
    }

    #[test]
    fn resolves_wave2c_stacklet_surgical_and_target_bci_options() {
        let mut parsed = WrapCheck::try_parse_from([
            "check",
            "--strategy",
            "surgical",
            "--target-bci-set",
            "foo.py:12@4,bar.py:30@8",
            "tests/test_a.py::test_x",
        ])
        .unwrap();
        let opts = PythonRuntimeOptions::for_check_args(&parsed.check);
        assert!(opts.surgical);
        assert_eq!(
            opts.target_bci_set,
            vec!["foo.py:12@4".to_string(), "bar.py:30@8".to_string()]
        );

        parsed.check.strategy = CliStrategy::Pct;
        parsed.check.perturbations.target_bci_set = None;
        let default_opts = PythonRuntimeOptions::for_check_args(&parsed.check);
        assert!(!default_opts.surgical);
        assert!(default_opts.target_bci_set.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn resolve_for_existing_recovers_recorded_venv_python_and_project_root() {
        use rewind_core::runner::{RunMode, RunRequest};
        use rewind_core::schema::{
            PerturbationConfig, RunStatus, StrategyKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE,
            DEFAULT_VIRTUAL_CPUS, DEFAULT_WALL_TIMEOUT_MS,
        };
        use rewind_core::snapshot::SnapshotRunConfig;
        use std::os::unix::fs::PermissionsExt;

        let proj_dir = std::env::temp_dir().join(format!(
            "rewindpy_existing_venv_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&proj_dir);
        let venv_dir = proj_dir.join(".venv-live");
        let venv_bin = venv_dir.join("bin");
        std::fs::create_dir_all(&venv_bin).unwrap();
        std::fs::create_dir_all(proj_dir.join("tests")).unwrap();
        std::fs::write(proj_dir.join("tests/test_a.py"), "def test_x(): pass\n").unwrap();
        std::fs::write(venv_dir.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();

        let fake_venv_py = venv_bin.join("python");
        std::fs::write(&fake_venv_py, "#!/bin/sh\necho '3.13.18'\necho '1'\n").unwrap();
        let mut perms = std::fs::metadata(&fake_venv_py).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_venv_py, perms).unwrap();

        let other_py = proj_dir.join("other_python");
        std::fs::write(&other_py, "#!/bin/sh\necho '3.12.9'\necho '0'\n").unwrap();
        let mut other_perms = std::fs::metadata(&other_py).unwrap().permissions();
        other_perms.set_mode(0o755);
        std::fs::set_permissions(&other_py, other_perms).unwrap();

        let make_record = |command: Vec<String>| RunRecord {
            format_version: 1,
            run_id: "rec-venv-001".to_string(),
            runtime: RuntimeKind::Python,
            runtime_version: "3.13.18".to_string(),
            target: "tests/test_a.py::test_x".to_string(),
            command,
            inputs_hash: "sha256:00".to_string(),
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: 100,
            timeout_virtual_ns: 1_000_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status: RunStatus::Pass,
            exit_code: 0,
            steps: 1,
            virtual_time_ns: 0,
            event_count: 1,
            event_hash: "sha256:11".to_string(),
            failure: None,
            started_at_utc: "2026-12-10T00:00:00Z".to_string(),
            duration_ms: 1,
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
        };

        let make_req = || RunRequest {
            runtime: RuntimeKind::Python,
            target: "tests/test_a.py::test_x".to_string(),
            mode: RunMode::Replay {
                parent_run_id: "rec-venv-001".to_string(),
                parent_dir: proj_dir.clone(),
            },
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: 100,
            timeout_virtual_ns: 1_000_000_000,
            debug: false,
            inputs_hash: "sha256:00".to_string(),
            runtime_version: "3.13.18".to_string(),
            unmanaged_block_ms: 2000,
            target_kind: "pytest".to_string(),
            preempt_on: "shared-op".to_string(),
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".to_string(),
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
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
            snapshot: SnapshotRunConfig::default(),
            no_warm_pool: false,
        };

        // 1. Absolute recorded venv python + two-arg `--project-root <dir>`
        let record_abs = make_record(vec![
            fake_venv_py.to_string_lossy().into_owned(),
            "-m".to_string(),
            "rewindpy.fork_server".to_string(),
            "--project-root".to_string(),
            proj_dir.to_string_lossy().into_owned(),
        ]);
        let backend_default = PythonBackend {
            extra: PythonCliExtra::default(),
        };
        let ctx_abs = backend_default
            .resolve_for_existing_detailed(&record_abs)
            .unwrap();
        let req = make_req();
        let cmd_abs = ctx_abs
            .adapter
            .build_command(&req, &proj_dir, &proj_dir.join(".worker_config.json"))
            .unwrap();
        assert_eq!(cmd_abs.program, fake_venv_py.to_string_lossy());
        assert!(cmd_abs
            .env
            .iter()
            .any(|(k, v)| k == "VIRTUAL_ENV" && v.as_str() == venv_dir.to_string_lossy().as_ref()));
        assert_eq!(cmd_abs.cwd.as_deref(), Some(proj_dir.as_path()));
        assert_eq!(ctx_abs.runtime_version.as_deref(), Some("3.13.18"));

        // 2. Relative recorded venv python resolved via `--project-root=<dir>`
        let record_rel = make_record(vec![
            ".venv-live/bin/python".to_string(),
            "-m".to_string(),
            "rewindpy.fork_server".to_string(),
            format!("--project-root={}", proj_dir.display()),
        ]);
        let ctx_rel = backend_default
            .resolve_for_existing_detailed(&record_rel)
            .unwrap();
        let cmd_rel = ctx_rel
            .adapter
            .build_command(&req, &proj_dir, &proj_dir.join(".worker_config.json"))
            .unwrap();
        assert_eq!(cmd_rel.program, fake_venv_py.to_string_lossy());
        assert!(cmd_rel
            .env
            .iter()
            .any(|(k, v)| k == "VIRTUAL_ENV" && v.as_str() == venv_dir.to_string_lossy().as_ref()));
        assert_eq!(cmd_rel.cwd.as_deref(), Some(proj_dir.as_path()));
        assert_eq!(ctx_rel.runtime_version.as_deref(), Some("3.13.18"));

        // 3. Explicit CLI `--python` overrides `record.command[0]`
        let backend_override = PythonBackend {
            extra: PythonCliExtra {
                python: Some(other_py.clone()),
                ..PythonCliExtra::default()
            },
        };
        let ctx_override = backend_override
            .resolve_for_existing_detailed(&record_abs)
            .unwrap();
        let cmd_override = ctx_override
            .adapter
            .build_command(&req, &proj_dir, &proj_dir.join(".worker_config.json"))
            .unwrap();
        assert_eq!(cmd_override.program, other_py.to_string_lossy());
        assert_eq!(ctx_override.runtime_version.as_deref(), Some("3.12.9"));

        // 4. Wrapped `unshare -rn sh -c ... _` netns command unwraps before recovering python and root.
        let wrapped_cmd = vec![
            "unshare".to_string(),
            "-rn".to_string(),
            "sh".to_string(),
            "-c".to_string(),
            "ip link set lo up || true; exec \"$@\"".to_string(),
            "_".to_string(),
            ".venv-live/bin/python".to_string(),
            "-m".to_string(),
            "rewindpy.fork_server".to_string(),
            "--project-root".to_string(),
            proj_dir.to_string_lossy().into_owned(),
        ];
        assert_eq!(
            extract_recorded_project_root(&wrapped_cmd).as_deref(),
            Some(proj_dir.as_path())
        );
        assert_eq!(
            extract_recorded_python(&wrapped_cmd, Some(proj_dir.as_path())).as_deref(),
            Some(fake_venv_py.as_path())
        );

        let _ = std::fs::remove_dir_all(&proj_dir);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_for_existing_detailed_recomputes_python_inputs_hash_and_detects_source_edits() {
        use rewind_cli_common::cli::{CliCommand, RewindCli};
        use rewind_cli_common::commands::detect_inputs_drift;
        use rewind_core::schema::{
            PerturbationConfig, RunStatus, StrategyKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE,
            DEFAULT_VIRTUAL_CPUS,
        };
        use std::os::unix::fs::PermissionsExt;

        let proj_dir = std::env::temp_dir().join(format!(
            "rewindpy_inputs_hash_drift_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&proj_dir);
        std::fs::create_dir_all(proj_dir.join("tests")).unwrap();
        std::fs::write(proj_dir.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        let test_file = proj_dir.join("tests/test_race.py");
        std::fs::write(&test_file, "def test_race(): assert 1 == 1\n").unwrap();

        let fake_py = proj_dir.join("fake_python.sh");
        std::fs::write(&fake_py, "#!/bin/sh\necho '3.12.0'\necho '1'\n").unwrap();
        let mut perms = std::fs::metadata(&fake_py).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_py, perms).unwrap();

        let cli = RewindCli::<PythonCliExtra>::try_parse_from([
            "rewindpy",
            "check",
            "--python",
            fake_py.to_str().unwrap(),
            "--clock-epoch",
            "dst",
            "--",
            &format!("{}::test_race", test_file.display()),
        ])
        .unwrap();
        let CliCommand::Check(check_args) = cli.command else {
            unreachable!();
        };
        let backend = PythonBackend { extra: cli.extra };
        let resolved = backend.resolve_for_check(&check_args, 30_000_000_000).unwrap();

        let mut rec = RunRecord {
            format_version: 1,
            run_id: "pyhash01".to_string(),
            runtime: RuntimeKind::Python,
            runtime_version: resolved.runtime_version.clone(),
            target: resolved.target.clone(),
            command: vec![
                fake_py.to_string_lossy().into_owned(),
                "-m".to_string(),
                "rewindpy.fork_server".to_string(),
                "--project-root".to_string(),
                proj_dir.to_string_lossy().into_owned(),
            ],
            inputs_hash: resolved.inputs_hash.clone(),
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: check_args.max_steps,
            timeout_virtual_ns: 30_000_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status: RunStatus::Pass,
            exit_code: 0,
            steps: 1,
            virtual_time_ns: 0,
            event_count: 1,
            event_hash: "sha256:11".to_string(),
            failure: None,
            started_at_utc: "2026-12-10T00:00:00Z".to_string(),
            duration_ms: 1,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".to_string(),
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: rewind_core::prng::perturbation_caps::DST_TIMEZONE.to_string(),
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
            perturbations: {
                let mut p = PerturbationConfig {
                    clock_epoch: Some(rewind_core::schema::ClockEpoch::Dst),
                    ..Default::default()
                };
                p.target_kind = Some(resolved.target_kind.clone());
                p.preempt_on = Some(resolved.preempt_on.clone());
                p
            },
        };
        assert_eq!(DEFAULT_TIMEZONE, "UTC");

        let plain_backend = PythonBackend {
            extra: PythonCliExtra::default(),
        };
        let unchanged = plain_backend.resolve_for_existing_detailed(&rec).unwrap();
        assert_eq!(
            unchanged.inputs_hash.as_deref(),
            Some(rec.inputs_hash.as_str()),
            "unchanged Python sources must reproduce identical inputs_hash"
        );
        assert!(detect_inputs_drift(&rec.inputs_hash, unchanged.inputs_hash.as_deref().unwrap()).is_none());

        // Modifying a Python test file changes recomputed inputs_hash and triggers inputsDrift.
        std::fs::write(&test_file, "def test_race(): assert 1 == 2\n").unwrap();
        let mutated = plain_backend.resolve_for_existing_detailed(&rec).unwrap();
        let new_hash = mutated
            .inputs_hash
            .as_deref()
            .expect("Python resolve_for_existing_detailed must return Some(inputs_hash)");
        assert_ne!(new_hash, rec.inputs_hash);
        assert!(detect_inputs_drift(&rec.inputs_hash, new_hash).is_some());

        // Suppress unused mut warning cleanly while also testing record drift baseline.
        rec.timezone = DEFAULT_TIMEZONE.to_string();
        let _ = std::fs::remove_dir_all(&proj_dir);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_for_check_classifies_target_token_before_joining_extra_flags() {
        use rewind_cli_common::cli::{CliCommand, RewindCli};
        use std::os::unix::fs::PermissionsExt;

        let proj_dir = std::env::temp_dir().join(format!(
            "rewindpy_target_flags_classify_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&proj_dir);
        std::fs::create_dir_all(&proj_dir).unwrap();
        let test_file = proj_dir.join("example_test.py");
        std::fs::write(&test_file, "def test_ok():\n    assert True\n").unwrap();
        let fake_py = proj_dir.join("fake_python.sh");
        std::fs::write(&fake_py, "#!/bin/sh\necho '3.12.0'\necho '1'\n").unwrap();
        let mut perms = std::fs::metadata(&fake_py).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_py, perms).unwrap();

        let target_str = test_file.to_string_lossy().into_owned();
        let cli = RewindCli::<PythonCliExtra>::try_parse_from([
            "rewindpy",
            "check",
            "--python",
            fake_py.to_str().unwrap(),
            "--",
            &target_str,
            "-q",
        ])
        .unwrap();
        let CliCommand::Check(check_args) = cli.command else {
            unreachable!();
        };
        let backend = PythonBackend { extra: cli.extra };
        let resolved = backend.resolve_for_check(&check_args, 1_000_000).unwrap();
        assert_eq!(resolved.target_kind, "pytest");
        assert_eq!(resolved.target, format!("{target_str} -q"));

        let _ = std::fs::remove_dir_all(&proj_dir);
    }

    #[cfg(unix)]
    #[test]
    fn uv_workspace_member_edits_invalidate_inputs_hash_and_match_existing() {
        use rewind_cli_common::cli::{CliCommand, RewindCli};
        use rewind_cli_common::commands::{detect_inputs_drift, CliBackend};
        use rewind_core::runner::RunMode;
        use rewind_core::schema::{
            PerturbationConfig, RunRecord, RuntimeKind, StrategyKind, DEFAULT_LOCALE,
            DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
        };
        use std::os::unix::fs::PermissionsExt;

        let ws_dir = std::env::temp_dir().join(format!(
            "rewindpy_uv_workspace_hash_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&ws_dir);
        let app_dir = ws_dir.join("packages/app");
        let shared_src = ws_dir.join("packages/shared/src/shared");
        std::fs::create_dir_all(app_dir.join("tests")).unwrap();
        std::fs::create_dir_all(&shared_src).unwrap();

        std::fs::write(
            ws_dir.join("pyproject.toml"),
            "[tool.uv.workspace]\nmembers = [\"packages/*\"]\n",
        )
        .unwrap();
        std::fs::write(ws_dir.join("uv.lock"), "version = 1\n").unwrap();
        std::fs::write(app_dir.join("pyproject.toml"), "[project]\nname = \"app\"\n").unwrap();
        let test_file = app_dir.join("tests/test_app.py");
        std::fs::write(&test_file, "from shared.helper import v\ndef test_a(): assert v() == 1\n").unwrap();
        let shared_helper = shared_src.join("helper.py");
        std::fs::write(&shared_helper, "def v(): return 1\n").unwrap();

        let fake_py = ws_dir.join("fake_python.sh");
        std::fs::write(&fake_py, "#!/bin/sh\necho '3.12.0'\necho '1'\n").unwrap();
        let mut perms = std::fs::metadata(&fake_py).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_py, perms).unwrap();

        let cli = RewindCli::<PythonCliExtra>::try_parse_from([
            "rewindpy",
            "check",
            "--python",
            fake_py.to_str().unwrap(),
            "--",
            &format!("{}::test_a", test_file.display()),
        ])
        .unwrap();
        let CliCommand::Check(check_args) = cli.command else {
            unreachable!();
        };
        let backend = PythonBackend { extra: cli.extra };
        let resolved1 = backend.resolve_for_check(&check_args, 30_000_000_000).unwrap();

        let rec = RunRecord {
            format_version: 1,
            run_id: "pyws01".to_string(),
            runtime: RuntimeKind::Python,
            runtime_version: resolved1.runtime_version.clone(),
            target: resolved1.target.clone(),
            command: vec![
                fake_py.to_string_lossy().into_owned(),
                "-m".to_string(),
                "rewindpy.fork_server".to_string(),
                "--project-root".to_string(),
                app_dir.to_string_lossy().into_owned(),
            ],
            inputs_hash: resolved1.inputs_hash.clone(),
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: check_args.max_steps,
            timeout_virtual_ns: 30_000_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status: rewind_core::schema::RunStatus::Pass,
            exit_code: 0,
            steps: 1,
            virtual_time_ns: 0,
            event_count: 1,
            event_hash: "sha256:11".to_string(),
            failure: None,
            started_at_utc: "2026-12-10T00:00:00Z".to_string(),
            duration_ms: 1,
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
            perturbations: {
                let mut p = PerturbationConfig::default();
                p.target_kind = Some(resolved1.target_kind.clone());
                p.preempt_on = Some(resolved1.preempt_on.clone());
                p
            },
        };
        let plain = PythonBackend {
            extra: PythonCliExtra::default(),
        };
        let unchanged = plain.resolve_for_existing_detailed(&rec).unwrap();
        assert_eq!(
            unchanged.inputs_hash.as_deref(),
            Some(resolved1.inputs_hash.as_str())
        );

        // Editing imported sibling workspace package must invalidate both check and existing hashes.
        std::fs::write(&shared_helper, "def v(): return 2\n").unwrap();
        let resolved2 = backend.resolve_for_check(&check_args, 30_000_000_000).unwrap();
        assert_ne!(resolved2.inputs_hash, resolved1.inputs_hash);
        let mutated = plain.resolve_for_existing_detailed(&rec).unwrap();
        let mutated_hash = mutated.inputs_hash.as_deref().unwrap();
        assert_eq!(mutated_hash, resolved2.inputs_hash);
        assert!(detect_inputs_drift(&rec.inputs_hash, mutated_hash).is_some());

        let _ = RunMode::Check;
        let _ = std::fs::remove_dir_all(&ws_dir);
    }

    #[cfg(unix)]
    #[test]
    fn o_rust_06_and_07_external_script_and_pytest_ini_invalidate_inputs_hash() {
        use rewind_cli_common::cli::{CliCommand, RewindCli};
        use rewind_cli_common::commands::{detect_inputs_drift, CliBackend};
        use rewind_core::schema::{
            PerturbationConfig, RunRecord, RuntimeKind, StrategyKind, DEFAULT_LOCALE,
            DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
        };
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!(
            "rewindpy_ext_and_ini_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let proj_dir = base.join("proj");
        let ext_dir = base.join("outside");
        std::fs::create_dir_all(&proj_dir).unwrap();
        std::fs::create_dir_all(&ext_dir).unwrap();
        std::fs::write(proj_dir.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        std::fs::write(proj_dir.join("pytest.ini"), "[pytest]\naddopts = -q\n").unwrap();
        let ext_script = ext_dir.join("ext_script.py");
        std::fs::write(&ext_script, "x = 1\n").unwrap();

        let fake_py = base.join("fake_python.sh");
        std::fs::write(&fake_py, "#!/bin/sh\necho '3.12.0'\necho '1'\n").unwrap();
        let mut perms = std::fs::metadata(&fake_py).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_py, perms).unwrap();

        let cli = RewindCli::<PythonCliExtra>::try_parse_from([
            "rewindpy",
            "check",
            "--python",
            fake_py.to_str().unwrap(),
            "--",
            ext_script.to_str().unwrap(),
        ])
        .unwrap();
        let CliCommand::Check(check_args) = cli.command else {
            unreachable!();
        };
        let backend = PythonBackend { extra: cli.extra };
        let resolved1 = backend
            .resolve_for_check_in(&check_args, 30_000_000_000, &proj_dir)
            .unwrap();

        let rec = RunRecord {
            format_version: 1,
            run_id: "pyext01".to_string(),
            runtime: RuntimeKind::Python,
            runtime_version: resolved1.runtime_version.clone(),
            target: resolved1.target.clone(),
            command: vec![
                fake_py.to_string_lossy().into_owned(),
                "-m".to_string(),
                "rewindpy.fork_server".to_string(),
                "--project-root".to_string(),
                proj_dir.to_string_lossy().into_owned(),
            ],
            inputs_hash: resolved1.inputs_hash.clone(),
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: check_args.max_steps,
            timeout_virtual_ns: 30_000_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status: rewind_core::schema::RunStatus::Pass,
            exit_code: 0,
            steps: 1,
            virtual_time_ns: 0,
            event_count: 1,
            event_hash: "sha256:11".to_string(),
            failure: None,
            started_at_utc: "2026-12-10T00:00:00Z".to_string(),
            duration_ms: 1,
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
            perturbations: {
                let mut p = PerturbationConfig::default();
                p.target_kind = Some(resolved1.target_kind.clone());
                p.preempt_on = Some(resolved1.preempt_on.clone());
                p
            },
        };
        let plain = PythonBackend {
            extra: PythonCliExtra::default(),
        };
        let unchanged = plain.resolve_for_existing_detailed(&rec).unwrap();
        assert_eq!(unchanged.inputs_hash.as_deref(), Some(resolved1.inputs_hash.as_str()));

        // Editing the external target script changes inputs_hash and triggers inputsDrift.
        std::fs::write(&ext_script, "x = 2\n").unwrap();
        let after_ext = plain.resolve_for_existing_detailed(&rec).unwrap();
        let h_ext = after_ext.inputs_hash.as_deref().unwrap();
        assert_ne!(h_ext, resolved1.inputs_hash);
        assert!(detect_inputs_drift(&resolved1.inputs_hash, h_ext).is_some());

        // Editing pytest.ini also changes inputs_hash.
        std::fs::write(proj_dir.join("pytest.ini"), "[pytest]\naddopts = -s\n").unwrap();
        let after_ini = plain.resolve_for_existing_detailed(&rec).unwrap();
        let h_ini = after_ini.inputs_hash.as_deref().unwrap();
        assert_ne!(h_ini, h_ext);

        // Relative target passed from a subdirectory that does not exist relative to project_root
        // resolves to an absolute path so hash_python_inputs_with_workspace still hashes it.
        let sub_dir = proj_dir.join("tools");
        std::fs::create_dir_all(&sub_dir).unwrap();
        let sub_script = sub_dir.join("run_me.py");
        std::fs::write(&sub_script, "y = 1\n").unwrap();
        let sub_cli = RewindCli::<PythonCliExtra>::try_parse_from([
            "rewindpy",
            "check",
            "--python",
            fake_py.to_str().unwrap(),
            "--",
            "run_me.py",
        ])
        .unwrap();
        let CliCommand::Check(sub_args) = sub_cli.command else {
            unreachable!();
        };
        let sub_backend = PythonBackend { extra: sub_cli.extra };
        let sub_resolved = sub_backend
            .resolve_for_check_in(&sub_args, 30_000_000_000, &sub_dir)
            .unwrap();
        assert_eq!(sub_resolved.target, sub_script.to_string_lossy());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn p_rust_01_multi_target_and_trailing_c_invalidate_python_inputs_hash() {
        use rewind_cli_common::cli::{CliCommand, RewindCli};
        use rewind_cli_common::commands::{detect_inputs_drift, CliBackend};
        use rewind_core::schema::{
            PerturbationConfig, RunRecord, RuntimeKind, StrategyKind, DEFAULT_LOCALE,
            DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
        };
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!(
            "rewindpy_multi_target_hash_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let proj_dir = base.join("proj");
        let ext_dir = base.join("outside");
        std::fs::create_dir_all(proj_dir.join("tests")).unwrap();
        std::fs::create_dir_all(&ext_dir).unwrap();
        std::fs::write(proj_dir.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        std::fs::write(
            proj_dir.join("tests/test_a.py"),
            "def test_one(): assert True\n",
        )
        .unwrap();
        let ext_test_b = ext_dir.join("test_b.py");
        std::fs::write(&ext_test_b, "def test_two(): assert True\n").unwrap();
        let ext_ini = ext_dir.join("extra_pytest.ini");
        std::fs::write(&ext_ini, "[pytest]\naddopts = -q\n").unwrap();

        let fake_py = base.join("fake_python.sh");
        std::fs::write(&fake_py, "#!/bin/sh\necho '3.12.0'\necho '1'\n").unwrap();
        let mut perms = std::fs::metadata(&fake_py).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_py, perms).unwrap();

        let cli = RewindCli::<PythonCliExtra>::try_parse_from([
            "rewindpy",
            "check",
            "--python",
            fake_py.to_str().unwrap(),
            "--",
            "tests/test_a.py::test_one",
            ext_test_b.to_str().unwrap(),
            "-c",
            ext_ini.to_str().unwrap(),
        ])
        .unwrap();
        let CliCommand::Check(check_args) = cli.command else {
            unreachable!();
        };
        let backend = PythonBackend { extra: cli.extra };
        let resolved1 = backend
            .resolve_for_check_in(&check_args, 30_000_000_000, &proj_dir)
            .unwrap();
        assert_eq!(resolved1.target_kind, "pytest");

        let rec = RunRecord {
            format_version: 1,
            run_id: "pymulti01".to_string(),
            runtime: RuntimeKind::Python,
            runtime_version: resolved1.runtime_version.clone(),
            target: resolved1.target.clone(),
            command: vec![
                fake_py.to_string_lossy().into_owned(),
                "-m".to_string(),
                "rewindpy.fork_server".to_string(),
                "--project-root".to_string(),
                proj_dir.to_string_lossy().into_owned(),
            ],
            inputs_hash: resolved1.inputs_hash.clone(),
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: check_args.max_steps,
            timeout_virtual_ns: 30_000_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status: rewind_core::schema::RunStatus::Pass,
            exit_code: 0,
            steps: 1,
            virtual_time_ns: 0,
            event_count: 1,
            event_hash: "sha256:11".to_string(),
            failure: None,
            started_at_utc: "2026-12-10T00:00:00Z".to_string(),
            duration_ms: 1,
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
            perturbations: {
                let mut p = PerturbationConfig::default();
                p.target_kind = Some(resolved1.target_kind.clone());
                p.preempt_on = Some(resolved1.preempt_on.clone());
                p
            },
        };
        let plain = PythonBackend {
            extra: PythonCliExtra::default(),
        };
        let unchanged = plain.resolve_for_existing_detailed(&rec).unwrap();
        assert_eq!(
            unchanged.inputs_hash.as_deref(),
            Some(resolved1.inputs_hash.as_str())
        );

        // Editing the second external target invalidates inputs_hash.
        std::fs::write(&ext_test_b, "def test_two(): assert False\n").unwrap();
        let after_b = plain.resolve_for_existing_detailed(&rec).unwrap();
        let h_b = after_b.inputs_hash.as_deref().unwrap();
        assert_ne!(h_b, resolved1.inputs_hash);
        assert!(detect_inputs_drift(&resolved1.inputs_hash, h_b).is_some());

        // Editing the trailing `-c` external config file also invalidates inputs_hash.
        std::fs::write(&ext_ini, "[pytest]\naddopts = -s\n").unwrap();
        let after_ini = plain.resolve_for_existing_detailed(&rec).unwrap();
        let h_ini = after_ini.inputs_hash.as_deref().unwrap();
        assert_ne!(h_ini, h_b);
        assert!(detect_inputs_drift(h_b, h_ini).is_some());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn q_rust_01_dot_pytest_ini_and_nested_pyproject_toml_invalidate_inputs_hash() {
        use rewind_cli_common::cli::{CliCommand, RewindCli};
        use rewind_cli_common::commands::{detect_inputs_drift, CliBackend};
        use rewind_core::schema::{
            PerturbationConfig, RunRecord, RuntimeKind, StrategyKind, DEFAULT_LOCALE,
            DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
        };
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!(
            "rewindpy_q_rust_01_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let proj_dir = base.join("proj");
        std::fs::create_dir_all(proj_dir.join("tests/sub")).unwrap();
        std::fs::create_dir_all(proj_dir.join("subpkg")).unwrap();
        std::fs::write(proj_dir.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        std::fs::write(
            proj_dir.join("tests/test_a.py"),
            "def test_one(): assert True\n",
        )
        .unwrap();

        let fake_py = base.join("fake_python.sh");
        std::fs::write(&fake_py, "#!/bin/sh\necho '3.12.0'\necho '1'\n").unwrap();
        let mut perms = std::fs::metadata(&fake_py).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_py, perms).unwrap();

        let cli = RewindCli::<PythonCliExtra>::try_parse_from([
            "rewindpy",
            "check",
            "--python",
            fake_py.to_str().unwrap(),
            "--",
            "tests/test_a.py::test_one",
        ])
        .unwrap();
        let CliCommand::Check(check_args) = cli.command else {
            unreachable!();
        };
        let backend = PythonBackend { extra: cli.extra };
        let resolved = backend
            .resolve_for_check_in(&check_args, 30_000_000_000, &proj_dir)
            .unwrap();

        let rec = RunRecord {
            format_version: 1,
            run_id: "qrust01".to_string(),
            runtime: RuntimeKind::Python,
            runtime_version: resolved.runtime_version.clone(),
            target: resolved.target.clone(),
            command: vec![
                fake_py.to_string_lossy().into_owned(),
                "-m".to_string(),
                "rewindpy.fork_server".to_string(),
                "--project-root".to_string(),
                proj_dir.to_string_lossy().into_owned(),
            ],
            inputs_hash: resolved.inputs_hash.clone(),
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: check_args.max_steps,
            timeout_virtual_ns: 30_000_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status: rewind_core::schema::RunStatus::Pass,
            exit_code: 0,
            steps: 1,
            virtual_time_ns: 0,
            event_count: 1,
            event_hash: "sha256:11".to_string(),
            failure: None,
            started_at_utc: "2026-12-10T00:00:00Z".to_string(),
            duration_ms: 1,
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
            perturbations: {
                let mut p = PerturbationConfig::default();
                p.target_kind = Some(resolved.target_kind.clone());
                p.preempt_on = Some(resolved.preempt_on.clone());
                p
            },
        };

        let plain = PythonBackend {
            extra: PythonCliExtra::default(),
        };
        let unchanged = plain.resolve_for_existing_detailed(&rec).unwrap();
        assert_eq!(
            unchanged.inputs_hash.as_deref(),
            Some(resolved.inputs_hash.as_str())
        );

        // Creating and editing `.pytest.ini` invalidates inputs_hash.
        std::fs::write(proj_dir.join(".pytest.ini"), "[pytest]\naddopts = -q\n").unwrap();
        let h_dot_ini_1 = plain
            .resolve_for_existing_detailed(&rec)
            .unwrap()
            .inputs_hash
            .unwrap();
        assert_ne!(h_dot_ini_1, resolved.inputs_hash);
        assert!(detect_inputs_drift(&resolved.inputs_hash, &h_dot_ini_1).is_some());

        std::fs::write(proj_dir.join(".pytest.ini"), "[pytest]\naddopts = -v\n").unwrap();
        let h_dot_ini_2 = plain
            .resolve_for_existing_detailed(&rec)
            .unwrap()
            .inputs_hash
            .unwrap();
        assert_ne!(h_dot_ini_2, h_dot_ini_1);

        // Creating and editing nested `.pytest.ini` invalidates inputs_hash.
        std::fs::write(proj_dir.join("tests/sub/.pytest.ini"), "[pytest]\nmarkers = slow\n").unwrap();
        let h_nested_ini = plain
            .resolve_for_existing_detailed(&rec)
            .unwrap()
            .inputs_hash
            .unwrap();
        assert_ne!(h_nested_ini, h_dot_ini_2);

        // Creating and editing nested `pyproject.toml` invalidates inputs_hash.
        std::fs::write(
            proj_dir.join("subpkg/pyproject.toml"),
            "[tool.pytest.ini_options]\naddopts = \"-ra\"\n",
        )
        .unwrap();
        let h_nested_pyproject_1 = plain
            .resolve_for_existing_detailed(&rec)
            .unwrap()
            .inputs_hash
            .unwrap();
        assert_ne!(h_nested_pyproject_1, h_nested_ini);

        std::fs::write(
            proj_dir.join("subpkg/pyproject.toml"),
            "[tool.pytest.ini_options]\naddopts = \"-x\"\n",
        )
        .unwrap();
        let h_nested_pyproject_2 = plain
            .resolve_for_existing_detailed(&rec)
            .unwrap()
            .inputs_hash
            .unwrap();
        assert_ne!(h_nested_pyproject_2, h_nested_pyproject_1);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn s_rust_01_replacing_venv_dependency_invalidates_python_result_cache() {
        use rewind_cli_common::cli::{CliCommand, RewindCli};
        use rewind_core::runner::{execute_single_run_detailed, RunMode, RunRequest};
        use rewind_core::schema::{
            StrategyKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
            DEFAULT_WALL_TIMEOUT_MS,
        };
        use rewind_core::snapshot::SnapshotRunConfig;
        use rewind_core::store::RunStore;
        use std::os::unix::fs::PermissionsExt;

        let _env_lock = crate::worker::tests::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev_no_cache = std::env::var_os("REWIND_NO_CACHE");
        let prev_pythonpath = std::env::var_os("PYTHONPATH");
        std::env::remove_var("REWIND_NO_CACHE");
        std::env::remove_var("PYTHONPATH");
        struct RestoreEnv {
            no_cache: Option<std::ffi::OsString>,
            pythonpath: Option<std::ffi::OsString>,
        }
        impl Drop for RestoreEnv {
            fn drop(&mut self) {
                match &self.no_cache {
                    Some(v) => std::env::set_var("REWIND_NO_CACHE", v),
                    None => std::env::remove_var("REWIND_NO_CACHE"),
                }
                match &self.pythonpath {
                    Some(v) => std::env::set_var("PYTHONPATH", v),
                    None => std::env::remove_var("PYTHONPATH"),
                }
            }
        }
        let _env_guard = RestoreEnv {
            no_cache: prev_no_cache,
            pythonpath: prev_pythonpath,
        };

        let base = std::env::temp_dir().join(format!(
            "rewindpy_s_rust_01_cache_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let proj_dir = base.join("proj");
        let venv_dir = proj_dir.join(".venv");
        let venv_bin = venv_dir.join("bin");
        let sp_dir = venv_dir.join("lib/python3.12/site-packages");
        let dist_info = sp_dir.join("dep-1.0.0.dist-info");
        let dep_pkg = sp_dir.join("dep");
        std::fs::create_dir_all(proj_dir.join("tests")).unwrap();
        std::fs::create_dir_all(&venv_bin).unwrap();
        std::fs::create_dir_all(&dist_info).unwrap();
        std::fs::create_dir_all(&dep_pkg).unwrap();

        std::fs::write(proj_dir.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        std::fs::write(proj_dir.join("uv.lock"), "version = 1\n").unwrap();
        std::fs::write(
            proj_dir.join("tests/test_app.py"),
            "import dep\ndef test_ok(): assert dep.VAL == 1\n",
        )
        .unwrap();
        std::fs::write(venv_dir.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
        std::fs::write(dist_info.join("METADATA"), "Name: dep\nVersion: 1.0.0\n").unwrap();
        std::fs::write(dist_info.join("RECORD"), "dep/__init__.py,sha256=aaa,8\n").unwrap();
        std::fs::write(dep_pkg.join("__init__.py"), "VAL = 1\n").unwrap();

        let count_file = base.join("worker_execs.txt");
        let fake_py = venv_bin.join("python");
        std::fs::write(
            &fake_py,
            format!(
                r#"#!/bin/sh
if [ "$1" = "-c" ]; then
  echo '3.12.0'
  echo '0'
  exit 0
fi
echo run >> "{count}"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$REWIND_CONFIG")
cat > "$run_dir/events.jsonl" <<'EOF'
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}}
{{"step":1,"t":0,"tid":"T0","kind":"MEM_READ","op":"read","loc":"test_app.py:2","res":"x","detail":""}}
EOF
printf 'RWSCHED-fake' > "$run_dir/schedule.bin"
cat > "$run_dir/.worker_result.json" <<'EOF'
{{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null,"targetReached":true,"targetEntry":true,"validCompletion":true}}
EOF
"#,
                count = count_file.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&fake_py).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_py, perms).unwrap();

        let cli = RewindCli::<PythonCliExtra>::try_parse_from([
            "rewindpy",
            "check",
            "--",
            "tests/test_app.py::test_ok",
        ])
        .unwrap();
        let CliCommand::Check(check_args) = cli.command else {
            unreachable!();
        };
        let backend = PythonBackend { extra: cli.extra };
        let resolved1 = backend
            .resolve_for_check_in(&check_args, 30_000_000_000, &proj_dir)
            .unwrap();

        let store = RunStore::new(base.join("runs"));
        let make_req = |inputs_hash: &str| RunRequest {
            runtime: RuntimeKind::Python,
            target: resolved1.target.clone(),
            mode: RunMode::Check,
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: check_args.max_steps,
            timeout_virtual_ns: 30_000_000_000,
            debug: false,
            inputs_hash: inputs_hash.to_string(),
            runtime_version: resolved1.runtime_version.clone(),
            unmanaged_block_ms: 2000,
            target_kind: resolved1.target_kind.clone(),
            preempt_on: resolved1.preempt_on.clone(),
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".to_string(),
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
            perturbations: resolved1.perturbations.clone(),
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
            snapshot: SnapshotRunConfig::default(),
            no_warm_pool: true,
        };

        let req1 = make_req(&resolved1.inputs_hash);
        let fp1 = resolved1.adapter.launch_fingerprint(&req1);
        let r1 = execute_single_run_detailed(&store, resolved1.adapter.as_ref(), &req1).unwrap();
        assert!(!r1.cache_hit);
        let r2 = execute_single_run_detailed(&store, resolved1.adapter.as_ref(), &req1).unwrap();
        assert!(r2.cache_hit, "identical venv & project state must hit ResultCache");

        // Replace installed dependency in `.venv` without touching project sources or `uv.lock`.
        std::fs::write(dist_info.join("METADATA"), "Name: dep\nVersion: 2.0.0\n").unwrap();
        std::fs::write(dist_info.join("RECORD"), "dep/__init__.py,sha256=bbb,8\n").unwrap();
        std::fs::write(dep_pkg.join("__init__.py"), "VAL = 2\n").unwrap();

        let resolved2 = backend
            .resolve_for_check_in(&check_args, 30_000_000_000, &proj_dir)
            .unwrap();
        assert_eq!(
            resolved1.inputs_hash, resolved2.inputs_hash,
            "workspace inputs_hash still excludes .venv"
        );
        assert_ne!(
            fp1,
            resolved2.adapter.launch_fingerprint(&req1),
            "launch_fingerprint must change when installed venv dependency mutates"
        );
        let r3 = execute_single_run_detailed(&store, resolved2.adapter.as_ref(), &req1).unwrap();
        assert!(
            !r3.cache_hit,
            "replacing dependency inside .venv must invalidate ResultCache pass"
        );
        let execs = std::fs::read_to_string(&count_file).unwrap();
        assert_eq!(execs.lines().count(), 2);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn u_rust_05_u_rust_06_u_rust_07_python_backend_and_cache_invalidation() {
        use rewind_cli_common::cli::{CliCommand, RewindCli};
        use rewind_core::runner::{execute_single_run_detailed, RunMode, RunRequest};
        use rewind_core::schema::{
            StrategyKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
            DEFAULT_WALL_TIMEOUT_MS,
        };
        use rewind_core::snapshot::SnapshotRunConfig;
        use rewind_core::store::RunStore;
        use std::os::unix::fs::PermissionsExt;

        let _env_lock = crate::worker::tests::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev_no_cache = std::env::var_os("REWIND_NO_CACHE");
        let prev_pythonpath = std::env::var_os("PYTHONPATH");
        std::env::remove_var("REWIND_NO_CACHE");
        std::env::remove_var("PYTHONPATH");
        struct RestoreEnv {
            no_cache: Option<std::ffi::OsString>,
            pythonpath: Option<std::ffi::OsString>,
        }
        impl Drop for RestoreEnv {
            fn drop(&mut self) {
                match &self.no_cache {
                    Some(v) => std::env::set_var("REWIND_NO_CACHE", v),
                    None => std::env::remove_var("REWIND_NO_CACHE"),
                }
                match &self.pythonpath {
                    Some(v) => std::env::set_var("PYTHONPATH", v),
                    None => std::env::remove_var("PYTHONPATH"),
                }
            }
        }
        let _env_guard = RestoreEnv {
            no_cache: prev_no_cache,
            pythonpath: prev_pythonpath,
        };

        let base = std::env::temp_dir().join(format!(
            "rewindpy_u_rust_05_06_07_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let proj_dir = base.join("proj");
        let venv_dir = proj_dir.join(".venv");
        let venv_bin = venv_dir.join("bin");
        std::fs::create_dir_all(proj_dir.join("target")).unwrap();
        std::fs::create_dir_all(proj_dir.join("tests")).unwrap();
        std::fs::create_dir_all(&venv_bin).unwrap();

        std::fs::write(proj_dir.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        std::fs::write(proj_dir.join("pytest.toml"), "[pytest]\naddopts = [\"-q\"]\n").unwrap();
        std::fs::write(proj_dir.join("target/__init__.py"), "VAL = 1\n").unwrap();
        std::fs::write(proj_dir.join("target/bytecode.pyc"), b"PYC-v1").unwrap();
        std::fs::write(
            proj_dir.join("tests/test_app.py"),
            "import target\ndef test_ok(): assert target.VAL == 1\n",
        )
        .unwrap();

        let count_file = base.join("worker_execs.txt");
        let fake_py = venv_bin.join("python");
        std::fs::write(
            &fake_py,
            format!(
                r#"#!/bin/sh
if [ "$1" = "-c" ]; then
  echo '3.12.0'
  echo '0'
  exit 0
fi
echo run >> "{count}"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$REWIND_CONFIG")
cat > "$run_dir/events.jsonl" <<'EOF'
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}}
{{"step":1,"t":0,"tid":"T0","kind":"MEM_READ","op":"read","loc":"test_app.py:2","res":"x","detail":""}}
EOF
printf 'RWSCHED-fake' > "$run_dir/schedule.bin"
cat > "$run_dir/.worker_result.json" <<'EOF'
{{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null,"targetReached":true,"targetEntry":true,"validCompletion":true}}
EOF
"#,
                count = count_file.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&fake_py).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_py, perms).unwrap();

        let cli = RewindCli::<PythonCliExtra>::try_parse_from([
            "rewindpy",
            "check",
            "--",
            "tests/test_app.py::test_ok",
        ])
        .unwrap();
        let CliCommand::Check(check_args) = cli.command else {
            unreachable!();
        };
        let backend = PythonBackend { extra: cli.extra };
        let store = RunStore::new(base.join("runs"));

        let run_once = || {
            let resolved = backend
                .resolve_for_check_in(&check_args, 30_000_000_000, &proj_dir)
                .unwrap();
            let req = RunRequest {
                runtime: RuntimeKind::Python,
                target: resolved.target.clone(),
                mode: RunMode::Check,
                strategy: StrategyKind::Pct,
                seed: 0,
                depth: 3,
                max_steps: check_args.max_steps,
                timeout_virtual_ns: 30_000_000_000,
                debug: false,
                inputs_hash: resolved.inputs_hash.clone(),
                runtime_version: resolved.runtime_version.clone(),
                unmanaged_block_ms: 2000,
                target_kind: resolved.target_kind.clone(),
                preempt_on: resolved.preempt_on.clone(),
                detect_external_io: false,
                fail_on_external_io: false,
                fault_inject: Vec::new(),
                granularity: "full".to_string(),
                virtual_cpus: DEFAULT_VIRTUAL_CPUS,
                timezone: DEFAULT_TIMEZONE.to_string(),
                locale: DEFAULT_LOCALE.to_string(),
                perturbations: resolved.perturbations.clone(),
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
                snapshot: SnapshotRunConfig::default(),
                no_warm_pool: true,
            };
            execute_single_run_detailed(&store, resolved.adapter.as_ref(), &req).unwrap()
        };

        assert!(!run_once().cache_hit);
        assert!(run_once().cache_hit);

        // U-RUST-05: editing Python package named `target` invalidates cached pass.
        std::fs::write(proj_dir.join("target/__init__.py"), "VAL = 2\n").unwrap();
        assert!(!run_once().cache_hit);

        // U-RUST-06: editing sourceless `.pyc` invalidates cached pass.
        std::fs::write(proj_dir.join("target/bytecode.pyc"), b"PYC-v2").unwrap();
        assert!(!run_once().cache_hit);

        // U-RUST-07: editing `pytest.toml` or `.pytest.toml` invalidates cached pass.
        std::fs::write(proj_dir.join("pytest.toml"), "[pytest]\naddopts = [\"-v\"]\n").unwrap();
        assert!(!run_once().cache_hit);
        std::fs::write(proj_dir.join(".pytest.toml"), "[pytest]\nxfail_strict = true\n").unwrap();
        assert!(!run_once().cache_hit);

        let execs = std::fs::read_to_string(&count_file).unwrap();
        assert_eq!(execs.lines().count(), 5);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn v_rust_04_05_06_project_data_installed_pyc_and_executable_pth_cache_invalidation() {
        use rewind_cli_common::cli::{CliCommand, RewindCli};
        use rewind_core::runner::{execute_single_run_detailed, RunMode, RunRequest};
        use rewind_core::schema::{
            StrategyKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
            DEFAULT_WALL_TIMEOUT_MS,
        };
        use rewind_core::snapshot::SnapshotRunConfig;
        use rewind_core::store::RunStore;
        use std::os::unix::fs::PermissionsExt;

        let _env_lock = crate::worker::tests::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev_no_cache = std::env::var_os("REWIND_NO_CACHE");
        let prev_pythonpath = std::env::var_os("PYTHONPATH");
        std::env::remove_var("REWIND_NO_CACHE");
        std::env::remove_var("PYTHONPATH");
        struct RestoreEnv {
            no_cache: Option<std::ffi::OsString>,
            pythonpath: Option<std::ffi::OsString>,
        }
        impl Drop for RestoreEnv {
            fn drop(&mut self) {
                match &self.no_cache {
                    Some(v) => std::env::set_var("REWIND_NO_CACHE", v),
                    None => std::env::remove_var("REWIND_NO_CACHE"),
                }
                match &self.pythonpath {
                    Some(v) => std::env::set_var("PYTHONPATH", v),
                    None => std::env::remove_var("PYTHONPATH"),
                }
            }
        }
        let _env_guard = RestoreEnv {
            no_cache: prev_no_cache,
            pythonpath: prev_pythonpath,
        };

        let base = std::env::temp_dir().join(format!(
            "rewindpy_v_rust_04_05_06_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let proj_dir = base.join("proj");
        let venv_dir = proj_dir.join(".venv");
        let venv_bin = venv_dir.join("bin");
        let sp_dir = venv_dir.join("lib/python3.12/site-packages");
        std::fs::create_dir_all(proj_dir.join("tests")).unwrap();
        std::fs::create_dir_all(&venv_bin).unwrap();
        std::fs::create_dir_all(sp_dir.join("dep/__pycache__")).unwrap();

        std::fs::write(proj_dir.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        std::fs::write(proj_dir.join("data.json"), "{\"expected\": 1}\n").unwrap();
        std::fs::write(
            proj_dir.join("tests/test_app.py"),
            "def test_ok(): pass\n",
        )
        .unwrap();
        std::fs::write(venv_dir.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
        std::fs::write(sp_dir.join("dep/mod.pyc"), b"PYC-v1").unwrap();

        let count_file = base.join("worker_execs.txt");
        let fake_py = venv_bin.join("python");
        std::fs::write(
            &fake_py,
            format!(
                r#"#!/bin/sh
if [ "$1" = "-c" ]; then
  echo '3.12.0'
  echo '0'
  exit 0
fi
echo run >> "{count}"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$REWIND_CONFIG")
cat > "$run_dir/events.jsonl" <<'EOF'
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}}
{{"step":1,"t":0,"tid":"T0","kind":"MEM_READ","op":"read","loc":"test_app.py:1","res":"x","detail":""}}
EOF
printf 'RWSCHED-fake' > "$run_dir/schedule.bin"
cat > "$run_dir/.worker_result.json" <<'EOF'
{{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null,"targetReached":true,"targetEntry":true,"validCompletion":true}}
EOF
"#,
                count = count_file.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&fake_py).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_py, perms).unwrap();

        let cli = RewindCli::<PythonCliExtra>::try_parse_from([
            "rewindpy",
            "check",
            "--",
            "tests/test_app.py::test_ok",
        ])
        .unwrap();
        let CliCommand::Check(check_args) = cli.command else {
            unreachable!();
        };
        let backend = PythonBackend { extra: cli.extra };
        let store = RunStore::new(base.join("runs"));

        let run_once = || {
            let resolved = backend
                .resolve_for_check_in(&check_args, 30_000_000_000, &proj_dir)
                .unwrap();
            let req = RunRequest {
                runtime: RuntimeKind::Python,
                target: resolved.target.clone(),
                mode: RunMode::Check,
                strategy: StrategyKind::Pct,
                seed: 0,
                depth: 3,
                max_steps: check_args.max_steps,
                timeout_virtual_ns: 30_000_000_000,
                debug: false,
                inputs_hash: resolved.inputs_hash.clone(),
                runtime_version: resolved.runtime_version.clone(),
                unmanaged_block_ms: 2000,
                target_kind: resolved.target_kind.clone(),
                preempt_on: resolved.preempt_on.clone(),
                detect_external_io: false,
                fail_on_external_io: false,
                fault_inject: Vec::new(),
                granularity: "full".to_string(),
                virtual_cpus: DEFAULT_VIRTUAL_CPUS,
                timezone: DEFAULT_TIMEZONE.to_string(),
                locale: DEFAULT_LOCALE.to_string(),
                perturbations: resolved.perturbations.clone(),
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
                snapshot: SnapshotRunConfig::default(),
                no_warm_pool: true,
            };
            let out = execute_single_run_detailed(&store, resolved.adapter.as_ref(), &req).unwrap();
            (out, resolved.inputs_hash)
        };

        let (r1, ih1) = run_once();
        assert!(!r1.cache_hit);
        assert!(!is_uncacheable_inputs_hash(&ih1));
        assert!(run_once().0.cache_hit);

        // V-RUST-04: editing project data.json invalidates cached pass.
        std::fs::write(proj_dir.join("data.json"), "{\"expected\": 2}\n").unwrap();
        let (r2, ih2) = run_once();
        assert!(!r2.cache_hit);
        assert_ne!(ih1, ih2);
        assert!(run_once().0.cache_hit);

        // V-RUST-05: editing installed sourceless .pyc outside __pycache__ invalidates cached pass.
        std::fs::write(sp_dir.join("dep/mod.pyc"), b"PYC-v2").unwrap();
        assert!(!run_once().0.cache_hit);
        assert!(run_once().0.cache_hit);

        // V-RUST-06: executable .pth in site-packages marks launch uncacheable and bypasses cache.
        std::fs::write(
            sp_dir.join("hook.pth"),
            "import sys; sys.path.append('/tmp/ext_hook')\n",
        )
        .unwrap();
        assert!(!run_once().0.cache_hit);
        assert!(!run_once().0.cache_hit);

        let execs = std::fs::read_to_string(&count_file).unwrap();
        assert_eq!(execs.lines().count(), 5);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn w_rust_03_w_rust_04_user_site_and_external_package_data_cache_invalidation() {
        use rewind_cli_common::cli::{CliCommand, RewindCli};
        use rewind_core::runner::{execute_single_run_detailed, RunMode, RunRequest};
        use rewind_core::schema::{
            StrategyKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
            DEFAULT_WALL_TIMEOUT_MS,
        };
        use rewind_core::snapshot::SnapshotRunConfig;
        use rewind_core::store::RunStore;
        use std::os::unix::fs::PermissionsExt;

        let _env_lock = crate::worker::tests::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev_no_cache = std::env::var_os("REWIND_NO_CACHE");
        let prev_pythonpath = std::env::var_os("PYTHONPATH");
        let prev_userbase = std::env::var_os("PYTHONUSERBASE");
        let prev_nousersite = std::env::var_os("PYTHONNOUSERSITE");
        let prev_pythonhome = std::env::var_os("PYTHONHOME");
        std::env::remove_var("REWIND_NO_CACHE");
        std::env::remove_var("PYTHONPATH");
        std::env::remove_var("PYTHONUSERBASE");
        std::env::remove_var("PYTHONNOUSERSITE");
        std::env::remove_var("PYTHONHOME");
        struct RestoreEnv {
            no_cache: Option<std::ffi::OsString>,
            pythonpath: Option<std::ffi::OsString>,
            userbase: Option<std::ffi::OsString>,
            nousersite: Option<std::ffi::OsString>,
            pythonhome: Option<std::ffi::OsString>,
        }
        impl Drop for RestoreEnv {
            fn drop(&mut self) {
                for (k, v) in [
                    ("REWIND_NO_CACHE", &self.no_cache),
                    ("PYTHONPATH", &self.pythonpath),
                    ("PYTHONUSERBASE", &self.userbase),
                    ("PYTHONNOUSERSITE", &self.nousersite),
                    ("PYTHONHOME", &self.pythonhome),
                ] {
                    match v {
                        Some(val) => std::env::set_var(k, val),
                        None => std::env::remove_var(k),
                    }
                }
            }
        }
        let _env_guard = RestoreEnv {
            no_cache: prev_no_cache,
            pythonpath: prev_pythonpath,
            userbase: prev_userbase,
            nousersite: prev_nousersite,
            pythonhome: prev_pythonhome,
        };

        let base = std::env::temp_dir().join(format!(
            "rewindpy_w_rust_03_04_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let ws_dir = base.join("ws");
        let proj_dir = ws_dir.join("packages/app");
        let shared_dir = ws_dir.join("packages/shared");
        let venv_dir = proj_dir.join(".venv");
        let venv_bin = venv_dir.join("bin");
        let fake_sys_bin = base.join("fake_sys/bin");
        let userbase = base.join("userbase");
        let user_sp = userbase.join("lib/python3.12/site-packages");

        std::fs::create_dir_all(proj_dir.join("tests")).unwrap();
        std::fs::create_dir_all(shared_dir.join("src/shared/data")).unwrap();
        std::fs::create_dir_all(&venv_bin).unwrap();
        std::fs::create_dir_all(&fake_sys_bin).unwrap();
        std::fs::create_dir_all(&user_sp).unwrap();

        std::fs::write(
            ws_dir.join("pyproject.toml"),
            "[tool.uv.workspace]\nmembers = [\"packages/*\"]\n",
        )
        .unwrap();
        std::fs::write(ws_dir.join("uv.lock"), "version = 1\n").unwrap();
        std::fs::write(proj_dir.join("pyproject.toml"), "[project]\nname = \"app\"\n").unwrap();
        std::fs::write(
            proj_dir.join("tests/test_app.py"),
            "def test_ok(): pass\n",
        )
        .unwrap();
        std::fs::write(
            shared_dir.join("pyproject.toml"),
            "[project]\nname = \"shared\"\n",
        )
        .unwrap();
        std::fs::write(shared_dir.join("src/shared/__init__.py"), "X = 1\n").unwrap();
        let ext_data = shared_dir.join("src/shared/data/schema.json");
        std::fs::write(&ext_data, "{\"v\":1}\n").unwrap();
        std::fs::write(
            venv_dir.join("pyvenv.cfg"),
            format!(
                "home = {}\ninclude-system-site-packages = true\n",
                fake_sys_bin.display()
            ),
        )
        .unwrap();
        let user_pkg = user_sp.join("user_dep.py");
        std::fs::write(&user_pkg, "VAL = 1\n").unwrap();
        std::env::set_var("PYTHONUSERBASE", &userbase);

        let count_file = base.join("worker_execs.txt");
        let fake_py = venv_bin.join("python");
        std::fs::write(
            &fake_py,
            format!(
                r#"#!/bin/sh
if [ "$1" = "-c" ]; then
  echo '3.12.0'
  echo '0'
  exit 0
fi
echo run >> "{count}"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$REWIND_CONFIG")
cat > "$run_dir/events.jsonl" <<'EOF'
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}}
{{"step":1,"t":0,"tid":"T0","kind":"MEM_READ","op":"read","loc":"test_app.py:1","res":"x","detail":""}}
EOF
printf 'RWSCHED-fake' > "$run_dir/schedule.bin"
cat > "$run_dir/.worker_result.json" <<'EOF'
{{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null,"targetReached":true,"targetEntry":true,"validCompletion":true}}
EOF
"#,
                count = count_file.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&fake_py).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_py, perms).unwrap();

        let cli = RewindCli::<PythonCliExtra>::try_parse_from([
            "rewindpy",
            "check",
            "--",
            "tests/test_app.py::test_ok",
        ])
        .unwrap();
        let CliCommand::Check(check_args) = cli.command else {
            unreachable!();
        };
        let backend = PythonBackend { extra: cli.extra };
        let store = RunStore::new(base.join("runs"));

        let run_once = || {
            let resolved = backend
                .resolve_for_check_in(&check_args, 30_000_000_000, &proj_dir)
                .unwrap();
            let req = RunRequest {
                runtime: RuntimeKind::Python,
                target: resolved.target.clone(),
                mode: RunMode::Check,
                strategy: StrategyKind::Pct,
                seed: 0,
                depth: 3,
                max_steps: check_args.max_steps,
                timeout_virtual_ns: 30_000_000_000,
                debug: false,
                inputs_hash: resolved.inputs_hash.clone(),
                runtime_version: resolved.runtime_version.clone(),
                unmanaged_block_ms: 2000,
                target_kind: resolved.target_kind.clone(),
                preempt_on: resolved.preempt_on.clone(),
                detect_external_io: false,
                fail_on_external_io: false,
                fault_inject: Vec::new(),
                granularity: "full".to_string(),
                virtual_cpus: DEFAULT_VIRTUAL_CPUS,
                timezone: DEFAULT_TIMEZONE.to_string(),
                locale: DEFAULT_LOCALE.to_string(),
                perturbations: resolved.perturbations.clone(),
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
                snapshot: SnapshotRunConfig::default(),
                no_warm_pool: true,
            };
            let out = execute_single_run_detailed(&store, resolved.adapter.as_ref(), &req).unwrap();
            (out, resolved.inputs_hash)
        };

        let (r1, ih1) = run_once();
        assert!(!r1.cache_hit);
        assert!(!is_uncacheable_inputs_hash(&ih1));
        assert!(run_once().0.cache_hit);

        // W-RUST-03: editing user-site package invalidates ResultCache when include-system-site-packages = true.
        std::fs::write(&user_pkg, "VAL = 2\n").unwrap();
        let (r2, _) = run_once();
        assert!(!r2.cache_hit);
        assert!(run_once().0.cache_hit);

        // W-RUST-04: editing external workspace package data JSON invalidates inputs_hash and ResultCache.
        std::fs::write(&ext_data, "{\"v\":2}\n").unwrap();
        let (r3, ih3) = run_once();
        assert!(!r3.cache_hit);
        assert_ne!(ih1, ih3);
        assert!(run_once().0.cache_hit);

        let execs = std::fs::read_to_string(&count_file).unwrap();
        assert_eq!(execs.lines().count(), 3);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn x_rust_05_pytest_pythonpath_external_roots_invalidate_inputs_hash_and_cache() {
        use rewind_cli_common::cli::{CliCommand, RewindCli};
        use rewind_cli_common::commands::{detect_inputs_drift, CliBackend};
        use rewind_core::runner::{execute_single_run_detailed, RunMode, RunRequest};
        use rewind_core::schema::{
            PerturbationConfig, RunStatus, StrategyKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE,
            DEFAULT_VIRTUAL_CPUS, DEFAULT_WALL_TIMEOUT_MS,
        };
        use rewind_core::snapshot::SnapshotRunConfig;
        use rewind_core::store::RunStore;
        use std::os::unix::fs::PermissionsExt;

        let _env_lock = crate::worker::tests::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev_no_cache = std::env::var_os("REWIND_NO_CACHE");
        let prev_pythonpath = std::env::var_os("PYTHONPATH");
        std::env::remove_var("REWIND_NO_CACHE");
        std::env::remove_var("PYTHONPATH");
        struct RestoreEnv {
            no_cache: Option<std::ffi::OsString>,
            pythonpath: Option<std::ffi::OsString>,
        }
        impl Drop for RestoreEnv {
            fn drop(&mut self) {
                match &self.no_cache {
                    Some(v) => std::env::set_var("REWIND_NO_CACHE", v),
                    None => std::env::remove_var("REWIND_NO_CACHE"),
                }
                match &self.pythonpath {
                    Some(v) => std::env::set_var("PYTHONPATH", v),
                    None => std::env::remove_var("PYTHONPATH"),
                }
            }
        }
        let _env_guard = RestoreEnv {
            no_cache: prev_no_cache,
            pythonpath: prev_pythonpath,
        };

        let base = std::env::temp_dir().join(format!(
            "rewindpy_x_rust_05_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let proj_dir = base.join("proj");
        let ext_shared = base.join("shared_lib");
        let ini_shared = base.join("ini_lib");
        let venv_bin = proj_dir.join(".venv/bin");
        for d in [
            proj_dir.join("tests"),
            proj_dir.join(".tox/extra"),
            ext_shared.clone(),
            ini_shared.clone(),
            venv_bin.clone(),
        ] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(proj_dir.join(".venv/pyvenv.cfg"), "home = /usr/bin\n").unwrap();
        std::fs::write(
            proj_dir.join("pyproject.toml"),
            r#"
[project]
name = "demo"

[tool.pytest.ini_options]
pythonpath = ["../shared_lib", ".tox/extra"]
"#,
        )
        .unwrap();
        std::fs::write(
            proj_dir.join("pytest.ini"),
            "[pytest]\npythonpath = ../ini_lib\n",
        )
        .unwrap();
        std::fs::write(
            proj_dir.join("tests/test_app.py"),
            "import helper\ndef test_ok(): assert helper.VAL == 1\n",
        )
        .unwrap();
        let ext_helper = ext_shared.join("helper.py");
        let ini_helper = ini_shared.join("ini_mod.py");
        let tox_helper = proj_dir.join(".tox/extra/tox_mod.py");
        std::fs::write(&ext_helper, "VAL = 1\n").unwrap();
        std::fs::write(&ini_helper, "INI = 1\n").unwrap();
        std::fs::write(&tox_helper, "TOX = 1\n").unwrap();

        let count_file = base.join("worker_execs.txt");
        let fake_py = venv_bin.join("python");
        std::fs::write(
            &fake_py,
            format!(
                r#"#!/bin/sh
if [ "$1" = "-c" ]; then
  echo '3.12.0'
  echo '0'
  exit 0
fi
echo run >> "{count}"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$REWIND_CONFIG")
cat > "$run_dir/events.jsonl" <<'EOF'
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}}
{{"step":1,"t":0,"tid":"T0","kind":"MEM_READ","op":"read","loc":"test_app.py:1","res":"x","detail":""}}
EOF
printf 'RWSCHED-fake' > "$run_dir/schedule.bin"
cat > "$run_dir/.worker_result.json" <<'EOF'
{{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null,"targetReached":true,"targetEntry":true,"validCompletion":true}}
EOF
"#,
                count = count_file.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&fake_py).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_py, perms).unwrap();

        let cli = RewindCli::<PythonCliExtra>::try_parse_from([
            "rewindpy",
            "check",
            "--",
            "tests/test_app.py::test_ok",
        ])
        .unwrap();
        let CliCommand::Check(check_args) = cli.command else {
            unreachable!();
        };
        let backend = PythonBackend { extra: cli.extra };
        let store = RunStore::new(base.join("runs"));

        let run_once = || {
            let resolved = backend
                .resolve_for_check_in(&check_args, 30_000_000_000, &proj_dir)
                .unwrap();
            let req = RunRequest {
                runtime: RuntimeKind::Python,
                target: resolved.target.clone(),
                mode: RunMode::Check,
                strategy: StrategyKind::Pct,
                seed: 0,
                depth: 3,
                max_steps: check_args.max_steps,
                timeout_virtual_ns: 30_000_000_000,
                debug: false,
                inputs_hash: resolved.inputs_hash.clone(),
                runtime_version: resolved.runtime_version.clone(),
                unmanaged_block_ms: 2000,
                target_kind: resolved.target_kind.clone(),
                preempt_on: resolved.preempt_on.clone(),
                detect_external_io: false,
                fail_on_external_io: false,
                fault_inject: Vec::new(),
                granularity: "full".to_string(),
                virtual_cpus: DEFAULT_VIRTUAL_CPUS,
                timezone: DEFAULT_TIMEZONE.to_string(),
                locale: DEFAULT_LOCALE.to_string(),
                perturbations: resolved.perturbations.clone(),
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
                snapshot: SnapshotRunConfig::default(),
                no_warm_pool: true,
            };
            let out = execute_single_run_detailed(&store, resolved.adapter.as_ref(), &req).unwrap();
            (out, resolved)
        };

        let (r1, res1) = run_once();
        assert!(!r1.cache_hit);
        assert!(!is_uncacheable_inputs_hash(&res1.inputs_hash));
        assert!(run_once().0.cache_hit);

        let rec = RunRecord {
            format_version: 1,
            run_id: "x_rust_05".to_string(),
            runtime: RuntimeKind::Python,
            runtime_version: res1.runtime_version.clone(),
            target: res1.target.clone(),
            command: vec![
                fake_py.to_string_lossy().into_owned(),
                "-m".to_string(),
                "rewindpy.fork_server".to_string(),
                "--project-root".to_string(),
                proj_dir.to_string_lossy().into_owned(),
            ],
            inputs_hash: res1.inputs_hash.clone(),
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: check_args.max_steps,
            timeout_virtual_ns: 30_000_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status: RunStatus::Pass,
            exit_code: 0,
            steps: 1,
            virtual_time_ns: 0,
            event_count: 2,
            event_hash: "sha256:11".to_string(),
            failure: None,
            started_at_utc: "2026-12-10T00:00:00Z".to_string(),
            duration_ms: 1,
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
            target_reached: Some(true),
            target_name: None,
            target_entry: Some(true),
            assertion_entry: None,
            causal_boundary_reached: None,
            valid_completion: Some(true),
            first_blocker: None,
            fault_telemetry: None,
            perturbation_induced: None,
            perturbation_kind: None,
            signature_matched: None,
            matched_signature: None,
            perturbations: {
                let mut p = PerturbationConfig::default();
                p.target_kind = Some(res1.target_kind.clone());
                p.preempt_on = Some(res1.preempt_on.clone());
                p
            },
        };
        let plain = PythonBackend {
            extra: PythonCliExtra::default(),
        };

        // Editing `[tool.pytest.ini_options].pythonpath` external module invalidates inputs_hash, drift, and cache.
        std::fs::write(&ext_helper, "VAL = 2\n").unwrap();
        let (r2, res2) = run_once();
        assert!(!r2.cache_hit);
        assert_ne!(res1.inputs_hash, res2.inputs_hash);
        let drift = plain
            .resolve_for_existing_detailed(&rec)
            .unwrap()
            .inputs_hash
            .unwrap();
        assert!(detect_inputs_drift(&res1.inputs_hash, &drift).is_some());

        // Editing `pytest.ini` pythonpath external module invalidates inputs_hash and cache.
        std::fs::write(&ini_helper, "INI = 2\n").unwrap();
        let (r3, res3) = run_once();
        assert!(!r3.cache_hit);
        assert_ne!(res2.inputs_hash, res3.inputs_hash);

        // Editing excluded-dir `.tox/extra` listed in `[tool.pytest.ini_options].pythonpath` also invalidates.
        std::fs::write(&tox_helper, "TOX = 2\n").unwrap();
        let (r4, res4) = run_once();
        assert!(!r4.cache_hit);
        assert_ne!(res3.inputs_hash, res4.inputs_hash);

        let execs = std::fs::read_to_string(&count_file).unwrap();
        assert_eq!(execs.lines().count(), 4);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn y_rust_01_y_rust_02_editable_data_and_system_site_cache_invalidation() {
        use rewind_cli_common::cli::{CliCommand, RewindCli};
        use rewind_core::runner::{execute_single_run_detailed, RunMode, RunRequest};
        use rewind_core::schema::{
            StrategyKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
            DEFAULT_WALL_TIMEOUT_MS,
        };
        use rewind_core::snapshot::SnapshotRunConfig;
        use rewind_core::store::RunStore;
        use std::os::unix::fs::PermissionsExt;

        let _env_lock = crate::worker::tests::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev_no_cache = std::env::var_os("REWIND_NO_CACHE");
        let prev_pythonpath = std::env::var_os("PYTHONPATH");
        let prev_userbase = std::env::var_os("PYTHONUSERBASE");
        let prev_nousersite = std::env::var_os("PYTHONNOUSERSITE");
        let prev_pythonhome = std::env::var_os("PYTHONHOME");
        std::env::remove_var("REWIND_NO_CACHE");
        std::env::remove_var("PYTHONPATH");
        std::env::remove_var("PYTHONUSERBASE");
        std::env::remove_var("PYTHONHOME");
        std::env::set_var("PYTHONNOUSERSITE", "1");
        struct RestoreEnv {
            no_cache: Option<std::ffi::OsString>,
            pythonpath: Option<std::ffi::OsString>,
            userbase: Option<std::ffi::OsString>,
            nousersite: Option<std::ffi::OsString>,
            pythonhome: Option<std::ffi::OsString>,
        }
        impl Drop for RestoreEnv {
            fn drop(&mut self) {
                for (k, v) in [
                    ("REWIND_NO_CACHE", &self.no_cache),
                    ("PYTHONPATH", &self.pythonpath),
                    ("PYTHONUSERBASE", &self.userbase),
                    ("PYTHONNOUSERSITE", &self.nousersite),
                    ("PYTHONHOME", &self.pythonhome),
                ] {
                    match v {
                        Some(val) => std::env::set_var(k, val),
                        None => std::env::remove_var(k),
                    }
                }
            }
        }
        let _env_guard = RestoreEnv {
            no_cache: prev_no_cache,
            pythonpath: prev_pythonpath,
            userbase: prev_userbase,
            nousersite: prev_nousersite,
            pythonhome: prev_pythonhome,
        };

        let base = std::env::temp_dir().join(format!(
            "rewindpy_y_rust_01_02_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);

        let proj_dir = base.join("proj");
        let venv_dir = proj_dir.join(".venv");
        let venv_bin = venv_dir.join("bin");
        let venv_sp = venv_dir.join("lib/python3.12/site-packages");
        let ed_pkg_dir = base.join("editable_dep");
        let sys_prefix = base.join("sys_py");
        let sys_bin = sys_prefix.join("bin");
        let sys_sp = sys_prefix.join("lib/python3.12/site-packages");

        for d in [
            proj_dir.join("tests"),
            venv_bin.clone(),
            venv_sp.clone(),
            ed_pkg_dir.join("edpkg/data"),
            sys_bin.clone(),
            sys_sp.clone(),
        ] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(proj_dir.join("pyproject.toml"), "[project]\nname = \"app\"\n").unwrap();
        std::fs::write(proj_dir.join("tests/test_app.py"), "def test_ok(): pass\n").unwrap();
        std::fs::write(
            venv_dir.join("pyvenv.cfg"),
            format!(
                "home = {}\ninclude-system-site-packages = true\n",
                sys_bin.display()
            ),
        )
        .unwrap();
        std::fs::write(venv_sp.join("ed.pth"), format!("{}\n", ed_pkg_dir.display())).unwrap();
        std::fs::write(ed_pkg_dir.join("edpkg/__init__.py"), "ED = 1\n").unwrap();
        let ed_value_json = ed_pkg_dir.join("edpkg/data/value.json");
        std::fs::write(&ed_value_json, "{\"v\":1}\n").unwrap();

        let sys_pkg = sys_sp.join("sys_dep.py");
        std::fs::write(&sys_pkg, "SYS = 1\n").unwrap();

        let count_file = base.join("worker_execs.txt");
        let stub_script = format!(
            r#"#!/bin/sh
if [ "$1" = "-c" ]; then
  echo '3.12.0'
  echo '0'
  exit 0
fi
echo run >> "{count}"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$REWIND_CONFIG")
cat > "$run_dir/events.jsonl" <<'EOF'
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}}
{{"step":1,"t":0,"tid":"T0","kind":"MEM_READ","op":"read","loc":"test_app.py:1","res":"x","detail":""}}
EOF
printf 'RWSCHED-fake' > "$run_dir/schedule.bin"
cat > "$run_dir/.worker_result.json" <<'EOF'
{{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null,"targetReached":true,"targetEntry":true,"validCompletion":true}}
EOF
"#,
            count = count_file.display()
        );
        let fake_venv_py = venv_bin.join("python");
        let fake_sys_py = sys_bin.join("python3");
        for py in [&fake_venv_py, &fake_sys_py] {
            std::fs::write(py, &stub_script).unwrap();
            let mut perms = std::fs::metadata(py).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(py, perms).unwrap();
        }

        let store = RunStore::new(base.join("runs"));
        let run_with_cli = |argv: &[&str]| {
            let cli = RewindCli::<PythonCliExtra>::try_parse_from(argv).unwrap();
            let CliCommand::Check(check_args) = cli.command else {
                unreachable!();
            };
            let backend = PythonBackend { extra: cli.extra };
            let resolved = backend
                .resolve_for_check_in(&check_args, 30_000_000_000, &proj_dir)
                .unwrap();
            let req = RunRequest {
                runtime: RuntimeKind::Python,
                target: resolved.target.clone(),
                mode: RunMode::Check,
                strategy: StrategyKind::Pct,
                seed: 0,
                depth: 3,
                max_steps: check_args.max_steps,
                timeout_virtual_ns: 30_000_000_000,
                debug: false,
                inputs_hash: resolved.inputs_hash.clone(),
                runtime_version: resolved.runtime_version.clone(),
                unmanaged_block_ms: 2000,
                target_kind: resolved.target_kind.clone(),
                preempt_on: resolved.preempt_on.clone(),
                detect_external_io: false,
                fail_on_external_io: false,
                fault_inject: Vec::new(),
                granularity: "full".to_string(),
                virtual_cpus: DEFAULT_VIRTUAL_CPUS,
                timezone: DEFAULT_TIMEZONE.to_string(),
                locale: DEFAULT_LOCALE.to_string(),
                perturbations: resolved.perturbations.clone(),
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
                snapshot: SnapshotRunConfig::default(),
                no_warm_pool: true,
            };
            execute_single_run_detailed(&store, resolved.adapter.as_ref(), &req).unwrap()
        };

        let venv_argv = ["rewindpy", "check", "--", "tests/test_app.py::test_ok"];
        assert!(!run_with_cli(&venv_argv).cache_hit);
        assert!(run_with_cli(&venv_argv).cache_hit);

        // Y-RUST-01: editing value.json inside an editable `.pth` package invalidates ResultCache.
        std::fs::write(&ed_value_json, "{\"v\":2}\n").unwrap();
        assert!(!run_with_cli(&venv_argv).cache_hit);
        assert!(run_with_cli(&venv_argv).cache_hit);

        // Y-RUST-02 (with include-system-site-packages = true): editing system package invalidates ResultCache.
        std::fs::write(&sys_pkg, "SYS = 2\n").unwrap();
        assert!(!run_with_cli(&venv_argv).cache_hit);
        assert!(run_with_cli(&venv_argv).cache_hit);

        // Y-RUST-02 (without a venv, PYTHONNOUSERSITE=1): editing system package invalidates ResultCache.
        let sys_py_str = fake_sys_py.to_string_lossy().into_owned();
        let no_venv_argv = [
            "rewindpy",
            "--python",
            sys_py_str.as_str(),
            "check",
            "--",
            "tests/test_app.py::test_ok",
        ];
        assert!(!run_with_cli(&no_venv_argv).cache_hit);
        assert!(run_with_cli(&no_venv_argv).cache_hit);

        std::fs::write(&sys_pkg, "SYS = 3\n").unwrap();
        assert!(!run_with_cli(&no_venv_argv).cache_hit);
        assert!(run_with_cli(&no_venv_argv).cache_hit);

        let execs = std::fs::read_to_string(&count_file).unwrap();
        assert_eq!(execs.lines().count(), 5);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn ac_rust_03_python_backend_multi_nodeid_targets_trigger_order_triage_as_suite() {
        use rewind_cli_common::cli::{CliCommand, RewindCli};
        use rewind_core::runner::{RunMode, RunRequest, WorkerAdapter, WorkerCommand};
        use rewind_core::schema::{PerturbationConfig, StrategyKind};
        use rewind_core::store::RunStore;
        use rewind_core::triage::{run_triage, TriageCategory, TriageRequest};
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!(
            "rewindpy_ac_rust_03_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let proj = base.join("proj");
        std::fs::create_dir_all(proj.join("tests")).unwrap();
        std::fs::write(proj.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        std::fs::write(
            proj.join("tests/test_a.py"),
            "def test_1(): pass\ndef test_2(): pass\n",
        )
        .unwrap();
        let fake_py = base.join("python3");
        std::fs::write(&fake_py, "#!/bin/sh\necho '3.12.0'\necho '0'\n").unwrap();
        std::fs::set_permissions(&fake_py, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cli = RewindCli::<PythonCliExtra>::try_parse_from([
            "rewindpy",
            "--python",
            fake_py.to_str().unwrap(),
            "check",
            "--",
            "tests/test_a.py::test_1",
            "tests/test_a.py::test_2",
        ])
        .unwrap();
        let CliCommand::Check(check_args) = cli.command else {
            unreachable!();
        };
        let backend = PythonBackend { extra: cli.extra };
        let resolved = backend
            .resolve_for_check_in(&check_args, 30_000_000_000, &proj)
            .unwrap();
        assert_eq!(
            resolved.target,
            "tests/test_a.py::test_1 tests/test_a.py::test_2"
        );
        assert_eq!(resolved.target_kind, "pytest");

        struct SeedFlipAdapter {
            cwd: PathBuf,
        }
        impl WorkerAdapter for SeedFlipAdapter {
            fn build_command(
                &self,
                req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let fail = req.perturbations.test_order_seed == Some(1);
                let script = if fail {
                    r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
{"step":1,"t":10,"tid":"T0","kind":"STEP","op":"line","loc":"test_a.py:1","res":"","detail":""}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":10,"failure":{"kind":"assertion","message":"order flip","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}
EOF
exit 1
"#
                } else {
                    r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
{"step":1,"t":10,"tid":"T0","kind":"STEP","op":"line","loc":"test_a.py:1","res":"","detail":""}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":10,"failure":null}
EOF
exit 0
"#
                };
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: Some(self.cwd.clone()),
                })
            }
        }

        let base_req = RunRequest {
            runtime: resolved.runtime,
            target: resolved.target,
            mode: RunMode::Check,
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 30_000_000_000,
            debug: false,
            inputs_hash: resolved.inputs_hash,
            runtime_version: resolved.runtime_version,
            unmanaged_block_ms: 2000,
            target_kind: resolved.target_kind,
            preempt_on: resolved.preempt_on,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".to_string(),
            virtual_cpus: resolved.virtual_cpus,
            timezone: resolved.timezone,
            locale: resolved.locale,
            perturbations: PerturbationConfig::default(),
            pct_horizon: None,
            conflict_sites: Vec::new(),
            first_concurrent_step: None,
            last_concurrent_step: None,
            pass_fast: false,
            no_cache: true,
            wall_timeout_ms: 5000,
            forced_step: None,
            forced_tid: None,
            record_branch_points: false,
            port_isolation: false,
            port_range_base: None,
            port_range_size: None,
            netns: false,
            snapshot: rewind_core::snapshot::SnapshotRunConfig::default(),
            no_warm_pool: false,
        };
        let mut triage_req = TriageRequest::new(base_req, proj.clone());
        triage_req.suite_tests = check_args.target.clone();
        let store = RunStore::new(base.join("runs"));
        let report = run_triage(&store, &SeedFlipAdapter { cwd: proj }, &triage_req).unwrap();
        assert_eq!(report.category, TriageCategory::OrderDependency);
        assert!(report.order_dependent);
        assert_eq!(report.runs_executed, 2);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn af_rust_04_external_script_import_dir_invalidates_inputs_hash_and_bypasses_cache_on_unreadable()
    {
        use rewind_cli_common::cli::{CliCommand, RewindCli};
        use rewind_cli_common::commands::{detect_inputs_drift, CliBackend};
        use rewind_core::runner::{execute_single_run_detailed, RunMode, RunRequest};
        use rewind_core::schema::{
            PerturbationConfig, RunRecord, RuntimeKind, StrategyKind, DEFAULT_LOCALE,
            DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS, DEFAULT_WALL_TIMEOUT_MS,
        };
        use rewind_core::snapshot::SnapshotRunConfig;
        use rewind_core::store::RunStore;
        use std::os::unix::fs::{symlink, PermissionsExt};

        let _env_lock = crate::worker::tests::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev_no_cache = std::env::var_os("REWIND_NO_CACHE");
        let prev_pythonpath = std::env::var_os("PYTHONPATH");
        std::env::remove_var("REWIND_NO_CACHE");
        std::env::remove_var("PYTHONPATH");
        struct RestoreEnv {
            no_cache: Option<std::ffi::OsString>,
            pythonpath: Option<std::ffi::OsString>,
        }
        impl Drop for RestoreEnv {
            fn drop(&mut self) {
                match &self.no_cache {
                    Some(v) => std::env::set_var("REWIND_NO_CACHE", v),
                    None => std::env::remove_var("REWIND_NO_CACHE"),
                }
                match &self.pythonpath {
                    Some(v) => std::env::set_var("PYTHONPATH", v),
                    None => std::env::remove_var("PYTHONPATH"),
                }
            }
        }
        let _env_guard = RestoreEnv {
            no_cache: prev_no_cache,
            pythonpath: prev_pythonpath,
        };

        let base = std::env::temp_dir().join(format!(
            "rewindpy_af_rust_04_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let proj_dir = base.join("proj");
        let ext_dir = base.join("outside_scripts");
        let venv_bin = proj_dir.join(".venv/bin");
        std::fs::create_dir_all(&proj_dir).unwrap();
        std::fs::create_dir_all(&ext_dir).unwrap();
        std::fs::create_dir_all(&venv_bin).unwrap();
        std::fs::write(proj_dir.join(".venv/pyvenv.cfg"), "home = /usr/bin\n").unwrap();
        std::fs::write(proj_dir.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();

        let ext_script = ext_dir.join("run_job.py");
        let ext_helper = ext_dir.join("helper_mod.py");
        let ext_data = ext_dir.join("data.json");
        std::fs::write(&ext_script, "import helper_mod\n").unwrap();
        std::fs::write(&ext_helper, "VAL = 1\n").unwrap();
        std::fs::write(&ext_data, "{\"v\":1}\n").unwrap();

        let count_file = base.join("exec_count.log");
        let fake_py = venv_bin.join("python");
        let stub = format!(
            r#"#!/bin/sh
if [ "$1" = "-c" ]; then
  echo '3.12.0'
  echo '1'
  exit 0
fi
echo run >> "{count}"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<'EOF'
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}}
{{"step":1,"t":0,"tid":"T0","kind":"MEM_READ","op":"read","loc":"run_job.py:1","res":"x","detail":""}}
EOF
printf 'RWSCHED-fake' > "$run_dir/schedule.bin"
cat > "$run_dir/.worker_result.json" <<'EOF'
{{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":10,"failure":null,"targetReached":true,"targetEntry":true,"validCompletion":true}}
EOF
exit 0
"#,
            count = count_file.display()
        );
        std::fs::write(&fake_py, stub).unwrap();
        let mut perms = std::fs::metadata(&fake_py).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_py, perms).unwrap();

        let resolve_now = || {
            let cli = RewindCli::<PythonCliExtra>::try_parse_from([
                "rewindpy",
                "--python",
                fake_py.to_str().unwrap(),
                "check",
                "--",
                ext_script.to_str().unwrap(),
            ])
            .unwrap();
            let CliCommand::Check(check_args) = cli.command else {
                unreachable!();
            };
            let backend = PythonBackend { extra: cli.extra };
            backend
                .resolve_for_check_in(&check_args, 30_000_000_000, &proj_dir)
                .unwrap()
        };

        let resolved1 = resolve_now();
        assert_eq!(resolved1.target_kind, "script");
        assert!(!is_uncacheable_inputs_hash(&resolved1.inputs_hash));

        let store = RunStore::new(base.join("runs"));
        let make_req = |resolved: &ResolvedRunContext| RunRequest {
            runtime: RuntimeKind::Python,
            target: resolved.target.clone(),
            mode: RunMode::Check,
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: 100_000,
            timeout_virtual_ns: 30_000_000_000,
            debug: false,
            inputs_hash: resolved.inputs_hash.clone(),
            runtime_version: resolved.runtime_version.clone(),
            unmanaged_block_ms: 2000,
            target_kind: resolved.target_kind.clone(),
            preempt_on: resolved.preempt_on.clone(),
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".to_string(),
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
            perturbations: resolved.perturbations.clone(),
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
            snapshot: SnapshotRunConfig::default(),
            no_warm_pool: true,
        };

        assert!(!execute_single_run_detailed(&store, resolved1.adapter.as_ref(), &make_req(&resolved1))
            .unwrap()
            .cache_hit);
        assert!(execute_single_run_detailed(&store, resolved1.adapter.as_ref(), &make_req(&resolved1))
            .unwrap()
            .cache_hit);

        // Editing sibling module in `script.parent()` invalidates inputs_hash, triggers drift,
        // and misses cache.
        let rec = RunRecord {
            format_version: 1,
            run_id: "pyext_script_01".to_string(),
            runtime: RuntimeKind::Python,
            runtime_version: resolved1.runtime_version.clone(),
            target: resolved1.target.clone(),
            command: vec![
                fake_py.to_string_lossy().into_owned(),
                "-m".to_string(),
                "rewindpy.fork_server".to_string(),
                "--project-root".to_string(),
                proj_dir.to_string_lossy().into_owned(),
            ],
            inputs_hash: resolved1.inputs_hash.clone(),
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: 100_000,
            timeout_virtual_ns: 30_000_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status: rewind_core::schema::RunStatus::Pass,
            exit_code: 0,
            steps: 1,
            virtual_time_ns: 0,
            event_count: 1,
            event_hash: "sha256:11".to_string(),
            failure: None,
            started_at_utc: "2026-12-10T00:00:00Z".to_string(),
            duration_ms: 1,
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
            perturbations: {
                let mut p = PerturbationConfig::default();
                p.target_kind = Some("script".to_string());
                p.preempt_on = Some(resolved1.preempt_on.clone());
                p
            },
        };
        std::fs::write(&ext_helper, "VAL = 2\n").unwrap();
        let resolved2 = resolve_now();
        assert_ne!(resolved2.inputs_hash, resolved1.inputs_hash);
        let existing_drift = PythonBackend {
            extra: PythonCliExtra::default(),
        }
        .resolve_for_existing_detailed(&rec)
        .unwrap();
        assert_eq!(
            existing_drift.inputs_hash.as_deref(),
            Some(resolved2.inputs_hash.as_str())
        );
        assert!(detect_inputs_drift(&resolved1.inputs_hash, &resolved2.inputs_hash).is_some());
        assert!(!execute_single_run_detailed(&store, resolved2.adapter.as_ref(), &make_req(&resolved2))
            .unwrap()
            .cache_hit);

        // Unreadable/broken symlink inside `script.parent()` marks inputs_hash and launch_fingerprint
        // uncacheable and bypasses cache.
        let broken = ext_dir.join("broken_import.py");
        symlink(ext_dir.join("missing.py"), &broken).unwrap();
        let resolved_uncacheable = resolve_now();
        assert!(is_uncacheable_inputs_hash(&resolved_uncacheable.inputs_hash));
        assert!(is_uncacheable_inputs_hash(
            &resolved_uncacheable
                .adapter
                .launch_fingerprint(&make_req(&resolved_uncacheable))
        ));
        assert!(!execute_single_run_detailed(
            &store,
            resolved_uncacheable.adapter.as_ref(),
            &make_req(&resolved_uncacheable)
        )
        .unwrap()
        .cache_hit);
        assert!(!execute_single_run_detailed(
            &store,
            resolved_uncacheable.adapter.as_ref(),
            &make_req(&resolved_uncacheable)
        )
        .unwrap()
        .cache_hit);

        let _ = std::fs::remove_dir_all(&base);
    }
}
