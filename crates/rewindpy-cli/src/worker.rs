use anyhow::Result;
use rewind_core::prng::SplitMix64;
use rewind_core::runner::{RunRequest, WorkerAdapter, WorkerCommand};
use std::env;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct PythonWorker {
    pub python_exe: PathBuf,
    pub project_root: PathBuf,
    pub pythonpath_entries: Vec<PathBuf>,
}

impl WorkerAdapter for PythonWorker {
    fn build_command(
        &self,
        req: &RunRequest,
        _run_dir: &Path,
        _config_path: &Path,
    ) -> Result<WorkerCommand> {
        let mut pp: Vec<PathBuf> = self.pythonpath_entries.clone();
        if let Some(existing) = env::var_os("PYTHONPATH") {
            for p in env::split_paths(&existing) {
                if !pp.contains(&p) {
                    pp.push(p);
                }
            }
        }
        let pythonpath = env::join_paths(pp)
            .map(|os| os.to_string_lossy().into_owned())
            .unwrap_or_default();

        let py_hash_seed = SplitMix64::python_hash_seed(req.seed).to_string();

        let mut env_vars = vec![
            ("PYTHONHASHSEED".to_string(), py_hash_seed),
            ("PYTHONUNBUFFERED".to_string(), "1".to_string()),
        ];
        if !pythonpath.is_empty() {
            env_vars.push(("PYTHONPATH".to_string(), pythonpath));
        }

        Ok(WorkerCommand {
            program: self.python_exe.to_string_lossy().into_owned(),
            args: vec!["-m".to_string(), "rewindpy.worker".to_string()],
            env: env_vars,
            cwd: Some(self.project_root.clone()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rewind_core::runner::RunMode;
    use rewind_core::schema::{RuntimeKind, StrategyKind};

    #[test]
    fn python_worker_sets_pythonhashseed_and_module_invocation() {
        let worker = PythonWorker {
            python_exe: PathBuf::from("/tmp/.venv/bin/python"),
            project_root: PathBuf::from("/tmp/proj"),
            pythonpath_entries: vec![PathBuf::from("/tmp/proj"), PathBuf::from("/tmp/repo/python/src")],
        };
        let req = RunRequest {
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
        };
        let cmd = worker
            .build_command(&req, Path::new("/tmp/run"), Path::new("/tmp/run/.worker_config.json"))
            .unwrap();
        assert_eq!(cmd.program, "/tmp/.venv/bin/python");
        assert_eq!(cmd.args, vec!["-m", "rewindpy.worker"]);
        let hs = cmd
            .env
            .iter()
            .find(|(k, _)| k == "PYTHONHASHSEED")
            .map(|(_, v)| v.as_str())
            .unwrap();
        assert_eq!(hs, "1167460305");
    }
}
