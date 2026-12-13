use anyhow::Result;
use rewind_core::prng::SplitMix64;
use rewind_core::runner::{RunMode, RunRequest, WorkerAdapter, WorkerCommand};
use rewind_core::schema::{DEFAULT_LOCALE, DEFAULT_TIMEZONE};
use rewind_core::snapshot::SnapshotMode;
use std::env;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct PythonWorker {
    pub has_rewindpy: bool,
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
        _run_dir: &Path,
        _config_path: &Path,
    ) -> Result<WorkerCommand> {
        let mut cmd = self.build_module_command(req, "rewindpy.worker");
        if let Some(k) = effective_turbo_prefix_until_step(req) {
            cmd.env
                .push(("REWIND_TURBO_PREFIX_UNTIL_STEP".to_string(), k.to_string()));
        }
        Ok(cmd)
    }

    fn build_server_command(&self, req: &RunRequest) -> Result<Option<WorkerCommand>> {
        if matches!(req.snapshot.mode, SnapshotMode::Criu | SnapshotMode::Vm) {
            return Ok(None);
        }
        if req.no_warm_pool || !self.is_fork_server_enabled() {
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use rewind_core::schema::{
        PerturbationConfig, RuntimeKind, StrategyKind, DEFAULT_WALL_TIMEOUT_MS,
    };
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
            has_rewindpy: false,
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
            no_warm_pool: false,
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
}
