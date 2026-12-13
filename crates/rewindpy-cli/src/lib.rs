pub mod project;
pub mod worker;

use anyhow::Result;
use clap::Args;
use project::{classify_target_kind, discover_project, PreemptOn, RunnerMode};
use rewind_cli_common::cli::{CheckArgs, CliStrategy};
use rewind_cli_common::commands::{CliBackend, ResolvedRunContext};
use rewind_core::hash::hash_python_inputs_with_config;
use rewind_core::runner::WorkerAdapter;
use rewind_core::schema::{
    RunRecord, RuntimeKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
};
use std::path::PathBuf;
use worker::PythonWorker;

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

    #[arg(long, global = true, value_enum, default_value_t = PreemptOn::SharedOp)]
    pub preempt_on: PreemptOn,
}

impl Default for PythonCliExtra {
    fn default() -> Self {
        Self {
            python: None,
            venv: None,
            runner: RunnerMode::Auto,
            preempt_on: PreemptOn::SharedOp,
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

fn resolve_preempt_on(cli: PreemptOn, pyproject_preempt_on: Option<&str>) -> String {
    match cli {
        PreemptOn::SharedOp => pyproject_preempt_on
            .map(str::to_string)
            .unwrap_or_else(|| "shared-op".to_string()),
        PreemptOn::Line => "line".to_string(),
        PreemptOn::Instruction => "instruction".to_string(),
    }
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
        let hint = args.target.first().map(|s| s.as_str());
        let proj = discover_project(
            self.extra.python.as_deref(),
            self.extra.venv.as_deref(),
            hint,
        )?;

        let target = if args.target.is_empty() {
            proj.tool_config
                .target
                .clone()
                .unwrap_or_else(|| ".".to_string())
        } else {
            join_target_args(&args.target)
        };

        let target_kind = classify_target_kind(
            self.extra.runner,
            &proj.tool_config,
            &proj.project_root,
            &target,
        );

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
        let inputs_hash = hash_python_inputs_with_config(
            &proj.project_root,
            &proj.python_version,
            &target,
            args.max_steps,
            timeout_virtual_ns,
            &[target_kind.clone(), preempt_on.clone()],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &perturbations,
        )?;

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

    fn resolve_for_existing(
        &self,
        record: &RunRecord,
    ) -> Result<(Box<dyn WorkerAdapter>, String, String)> {
        let proj = discover_project(
            self.extra.python.as_deref(),
            self.extra.venv.as_deref(),
            Some(&record.target),
        )?;
        let target_kind = if self.extra.runner == RunnerMode::Auto {
            record.target_kind().map(|s| s.to_string()).unwrap_or_else(|| {
                classify_target_kind(
                    self.extra.runner,
                    &proj.tool_config,
                    &proj.project_root,
                    &record.target,
                )
            })
        } else {
            classify_target_kind(
                self.extra.runner,
                &proj.tool_config,
                &proj.project_root,
                &record.target,
            )
        };
        let preempt_on = if self.extra.preempt_on == PreemptOn::SharedOp {
            record.preempt_on().map(|s| s.to_string()).unwrap_or_else(|| {
                resolve_preempt_on(
                    self.extra.preempt_on,
                    proj.tool_config.preempt_on.as_deref(),
                )
            })
        } else {
            resolve_preempt_on(
                self.extra.preempt_on,
                proj.tool_config.preempt_on.as_deref(),
            )
        };

        let python_exe = if self.extra.python.is_none() && self.extra.venv.is_none() {
            if let Some(cmd_py) = record.command.first() {
                let p = PathBuf::from(cmd_py);
                if p.is_file() {
                    p
                } else {
                    proj.python_exe
                }
            } else {
                proj.python_exe
            }
        } else {
            proj.python_exe
        };

        let runtime_opts = PythonRuntimeOptions::from_env();
        let adapter = PythonWorker {
            python_exe,
            venv_dir: proj.venv_dir,
            project_root: proj.project_root,
            has_rewindpy: proj.has_rewindpy,
            pythonpath_entries: proj.pythonpath_entries,
            use_stacklets: runtime_opts.use_stacklets,
            target_bci_set: runtime_opts.target_bci_set,
            surgical: runtime_opts.surgical,
        };

        Ok((Box::new(adapter), target_kind, preempt_on))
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
        assert_eq!(def.preempt_on, PreemptOn::SharedOp);
        assert_eq!(def.preempt_on.as_str(), "shared-op");

        let parsed_default = Wrap::try_parse_from(["rewindpy"]).unwrap();
        assert_eq!(parsed_default.extra.preempt_on, PreemptOn::SharedOp);
        assert_eq!(
            resolve_preempt_on(parsed_default.extra.preempt_on, None),
            "shared-op"
        );
        assert_eq!(
            resolve_preempt_on(parsed_default.extra.preempt_on, Some("line")),
            "line"
        );

        let parsed_line = Wrap::try_parse_from(["rewindpy", "--preempt-on", "line"]).unwrap();
        assert_eq!(parsed_line.extra.preempt_on, PreemptOn::Line);
        assert_eq!(
            resolve_preempt_on(parsed_line.extra.preempt_on, Some("instruction")),
            "line"
        );

        let parsed_instr =
            Wrap::try_parse_from(["rewindpy", "--preempt-on", "instruction"]).unwrap();
        assert_eq!(parsed_instr.extra.preempt_on, PreemptOn::Instruction);
        assert_eq!(
            resolve_preempt_on(parsed_instr.extra.preempt_on, Some("line")),
            "instruction"
        );

        let parsed_shared =
            Wrap::try_parse_from(["rewindpy", "--preempt-on", "shared-op"]).unwrap();
        assert_eq!(parsed_shared.extra.preempt_on, PreemptOn::SharedOp);
        let parsed_alias = Wrap::try_parse_from(["rewindpy", "--preempt-on", "shared_op"]).unwrap();
        assert_eq!(parsed_alias.extra.preempt_on, PreemptOn::SharedOp);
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
                python: Some(fake_py),
                preempt_on: PreemptOn::Instruction,
                ..PythonCliExtra::default()
            },
        };
        let (_adapter, _target_kind, preempt_override) =
            backend_override.resolve_for_existing(&record).unwrap();
        assert_eq!(preempt_override, "instruction");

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
}
