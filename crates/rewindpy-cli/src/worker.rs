use anyhow::Result;
use rewind_core::prng::SplitMix64;
use rewind_core::runner::{RunRequest, WorkerAdapter, WorkerCommand};
use rewind_core::schema::{DEFAULT_LOCALE, DEFAULT_TIMEZONE};
use std::env;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct PythonWorker {
    pub python_exe: PathBuf,
    pub venv_dir: Option<PathBuf>,
    pub project_root: PathBuf,
    pub pythonpath_entries: Vec<PathBuf>,
}

fn parse_env_bool(name: &str) -> Option<bool> {
    let val = env::var(name).ok()?;
    match val.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" => Some(true),
        "0" | "false" | "no" => Some(false),
        _ => None,
    }
}

impl PythonWorker {
    fn build_python_env(&self, req: &RunRequest) -> Vec<(String, String)> {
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
        if parse_env_bool("REWIND_FORK_SERVER") == Some(false)
            || parse_env_bool("REWIND_WARM_WORKER") == Some(false)
        {
            return false;
        }
        if parse_env_bool("REWIND_FORK_SERVER") == Some(true)
            || parse_env_bool("REWIND_WARM_WORKER") == Some(true)
        {
            return true;
        }
        self.pythonpath_entries
            .iter()
            .any(|p| p.join("rewindpy/fork_server.py").is_file())
    }
}

impl WorkerAdapter for PythonWorker {
    fn build_command(
        &self,
        req: &RunRequest,
        _run_dir: &Path,
        _config_path: &Path,
    ) -> Result<WorkerCommand> {
        Ok(self.build_module_command(req, "rewindpy.worker"))
    }

    fn build_server_command(&self, req: &RunRequest) -> Result<Option<WorkerCommand>> {
        if !self.is_fork_server_enabled() {
            return Ok(None);
        }
        Ok(Some(self.build_module_command(req, "rewindpy.fork_server")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rewind_core::runner::RunMode;
    use rewind_core::schema::{PerturbationConfig, RuntimeKind, StrategyKind, DEFAULT_WALL_TIMEOUT_MS};
    use std::fs;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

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
            python_exe: PathBuf::from("/tmp/.venv/bin/python"),
            venv_dir: Some(PathBuf::from("/tmp/.venv")),
            project_root: PathBuf::from("/tmp/proj"),
            pythonpath_entries,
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
        }
    }

    #[test]
    fn python_worker_sets_pythonhashseed_and_module_invocation() {
        let worker = sample_worker(vec![
            PathBuf::from("/tmp/proj"),
            PathBuf::from("/tmp/repo/python/src"),
        ]);
        let req = sample_req();
        let cmd = worker
            .build_command(&req, Path::new("/tmp/run"), Path::new("/tmp/run/.worker_config.json"))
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
        let _guard = EnvVarGuard::new(&["REWIND_FORK_SERVER", "REWIND_WARM_WORKER"]);

        env::remove_var("REWIND_FORK_SERVER");
        env::remove_var("REWIND_WARM_WORKER");

        let empty_dir = TempDirGuard::new("no_fork_server");
        let worker_without_server = sample_worker(vec![empty_dir.path.clone()]);
        let req = sample_req();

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
        assert_eq!(cmd.args, vec!["-m", "rewindpy.fork_server"]);
        assert_eq!(cmd.env, worker_without_server.build_command(&req, Path::new(""), Path::new("")).unwrap().env);

        // Opt-in via REWIND_WARM_WORKER=true.
        env::remove_var("REWIND_FORK_SERVER");
        env::set_var("REWIND_WARM_WORKER", "true");
        let warm_cmd = worker_without_server
            .build_server_command(&req)
            .unwrap()
            .expect("REWIND_WARM_WORKER=true should enable fork server");
        assert_eq!(warm_cmd.args, vec!["-m", "rewindpy.fork_server"]);

        // Auto-enabled when fork_server.py exists in pythonpath_entries.
        env::remove_var("REWIND_FORK_SERVER");
        env::remove_var("REWIND_WARM_WORKER");
        let server_dir = TempDirGuard::new("with_fork_server");
        let rewindpy_pkg = server_dir.path.join("rewindpy");
        fs::create_dir_all(&rewindpy_pkg).unwrap();
        fs::write(rewindpy_pkg.join("fork_server.py"), "# stub\n").unwrap();

        let worker_with_server = sample_worker(vec![server_dir.path.clone()]);
        let auto_cmd = worker_with_server
            .build_server_command(&req)
            .unwrap()
            .expect("fork_server.py on pythonpath should auto-enable fork server");
        assert_eq!(auto_cmd.args, vec!["-m", "rewindpy.fork_server"]);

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
}
