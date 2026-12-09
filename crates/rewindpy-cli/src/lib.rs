pub mod project;
pub mod worker;

use anyhow::Result;
use clap::Args;
use project::{classify_target_kind, discover_project, PreemptOn, RunnerMode};
use rewind_cli_common::cli::CheckArgs;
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

    #[arg(long, global = true, value_enum, default_value_t = PreemptOn::Line)]
    pub preempt_on: PreemptOn,
}

impl Default for PythonCliExtra {
    fn default() -> Self {
        Self {
            python: None,
            venv: None,
            runner: RunnerMode::Auto,
            preempt_on: PreemptOn::Line,
        }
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
            args.target.join(" ")
        };

        let target_kind =
            classify_target_kind(self.extra.runner, &proj.tool_config, &proj.project_root, &target);

        let preempt_on = match self.extra.preempt_on {
            PreemptOn::Line => proj
                .tool_config
                .preempt_on
                .clone()
                .unwrap_or_else(|| "line".to_string()),
            PreemptOn::Instruction => "instruction".to_string(),
        };

        let perturbations = args.perturbations.to_config();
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

        let adapter = PythonWorker {
            python_exe: proj.python_exe,
            venv_dir: proj.venv_dir,
            project_root: proj.project_root,
            pythonpath_entries: proj.pythonpath_entries,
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
        let target_kind = classify_target_kind(
            self.extra.runner,
            &proj.tool_config,
            &proj.project_root,
            &record.target,
        );
        let preempt_on = self.extra.preempt_on.as_str().to_string();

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

        let adapter = PythonWorker {
            python_exe,
            venv_dir: proj.venv_dir,
            project_root: proj.project_root,
            pythonpath_entries: proj.pythonpath_entries,
        };

        Ok((Box::new(adapter), target_kind, preempt_on))
    }
}
