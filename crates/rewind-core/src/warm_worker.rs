use crate::cache::{is_clean_deterministic_pass, CachedPassResult, CACHE_FORMAT_VERSION};
use crate::runner::{
    build_worker_env_map, check_result_cache, execute_single_run_detailed, finalize_worker_run,
    prepare_run, RunRequest, SingleRunOutcome, WorkerAdapter, WorkerCommand,
};
use crate::schema::{RunStatus, WorkerConfig, WorkerResult};
use crate::store::RunStore;
use anyhow::{bail, Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

/// Newline-delimited JSON-RPC request sent to a persistent warm worker process.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum WarmWorkerRequest {
    Ping,
    Run {
        config: WorkerConfig,
        env: BTreeMap<String, String>,
    },
    Shutdown,
}

/// Configuration for [`WarmWorkerPool`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WarmWorkerPoolConfig {
    pub max_workers: usize,
    pub verify_sample_interval: Option<usize>,
}

impl Default for WarmWorkerPoolConfig {
    fn default() -> Self {
        Self {
            max_workers: 4,
            verify_sample_interval: Some(20),
        }
    }
}

/// Execution counters recorded by [`WarmWorkerPool`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WarmWorkerStats {
    pub warm_runs: usize,
    pub fallback_runs: usize,
    pub verified_samples: usize,
    pub verification_mismatches: usize,
}

/// Client managing a single persistent warm worker process over stdin/stdout JSON lines.
pub struct WarmWorkerClient {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    stdout: Option<BufReader<ChildStdout>>,
}

impl WarmWorkerClient {
    /// Spawn a persistent warm worker from `cmd` and perform the `ping` handshake.
    pub fn spawn(cmd_spec: &WorkerCommand) -> Result<Self> {
        let mut cmd = Command::new(&cmd_spec.program);
        cmd.args(&cmd_spec.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(cwd) = &cmd_spec.cwd {
            cmd.current_dir(cwd);
        }
        for (k, v) in &cmd_spec.env {
            cmd.env(k, v);
        }

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn warm worker '{}'", cmd_spec.program))?;
        let stdin = child
            .stdin
            .take()
            .context("warm worker stdin was not piped")?;
        let stdout = child
            .stdout
            .take()
            .context("warm worker stdout was not piped")?;

        let mut client = Self {
            child: Some(child),
            stdin: Some(stdin),
            stdout: Some(BufReader::new(stdout)),
        };
        client.ping()?;
        Ok(client)
    }

    fn send_request(&mut self, req: &WarmWorkerRequest) -> Result<()> {
        let stdin = self
            .stdin
            .as_mut()
            .context("warm worker stdin is closed")?;
        let mut line = serde_json::to_string(req)?;
        line.push('\n');
        stdin.write_all(line.as_bytes())?;
        stdin.flush()?;
        Ok(())
    }

    fn read_non_empty_line(&mut self) -> Result<String> {
        let stdout = self
            .stdout
            .as_mut()
            .context("warm worker stdout is closed")?;
        let mut line = String::new();
        loop {
            line.clear();
            let n = stdout.read_line(&mut line)?;
            if n == 0 {
                bail!("warm worker closed stdout unexpectedly (EOF)");
            }
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                return Ok(trimmed.to_string());
            }
        }
    }

    /// Send `{"op":"ping"}` and validate a `pong` / `ready` / `{"ok":true}` handshake reply.
    pub fn ping(&mut self) -> Result<()> {
        self.send_request(&WarmWorkerRequest::Ping)?;
        let line = self.read_non_empty_line()?;
        if line.eq_ignore_ascii_case("pong") || line.eq_ignore_ascii_case("ready") {
            return Ok(());
        }
        let val: serde_json::Value = serde_json::from_str(&line)
            .with_context(|| format!("invalid warm worker ping response: {line}"))?;
        let ok = val.get("ok").and_then(|v| v.as_bool()) == Some(true)
            || val
                .get("op")
                .and_then(|v| v.as_str())
                .is_some_and(|s| s.eq_ignore_ascii_case("pong") || s.eq_ignore_ascii_case("ready"))
            || val.get("status").and_then(|v| v.as_str()).is_some_and(|s| {
                s.eq_ignore_ascii_case("pong")
                    || s.eq_ignore_ascii_case("ready")
                    || s.eq_ignore_ascii_case("ok")
            });
        if !ok {
            bail!("unexpected warm worker ping response: {line}");
        }
        Ok(())
    }

    /// Send a `Run` request and decode the resulting `WorkerResult` line.
    pub fn run(
        &mut self,
        config: &WorkerConfig,
        env: &BTreeMap<String, String>,
    ) -> Result<WorkerResult> {
        self.send_request(&WarmWorkerRequest::Run {
            config: config.clone(),
            env: env.clone(),
        })?;
        let line = self.read_non_empty_line()?;
        let val: serde_json::Value = serde_json::from_str(&line)
            .with_context(|| format!("invalid warm worker result JSON: {line}"))?;
        if val
            .get("op")
            .and_then(|v| v.as_str())
            .is_some_and(|s| s == "result")
        {
            let inner = val
                .get("result")
                .cloned()
                .context("warm worker result wrapper missing 'result' field")?;
            serde_json::from_value(inner).context("failed to decode wrapped WorkerResult")
        } else {
            serde_json::from_value(val).context("failed to decode WorkerResult")
        }
    }

    fn shutdown_inner(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        if let Some(mut stdin) = self.stdin.take() {
            if let Ok(mut line) = serde_json::to_string(&WarmWorkerRequest::Shutdown) {
                line.push('\n');
                let _ = stdin.write_all(line.as_bytes());
                let _ = stdin.flush();
            }
            drop(stdin);
        }
        drop(self.stdout.take());

        for _ in 0..20 {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    }

    /// Gracefully shut down the warm worker process.
    pub fn shutdown(mut self) {
        self.shutdown_inner();
    }
}

impl Drop for WarmWorkerClient {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

struct PoolState {
    idle: Vec<WarmWorkerClient>,
    in_flight: usize,
}

enum CheckoutOutcome {
    Client(WarmWorkerClient),
    Fallback,
}

/// Thread-safe pool of persistent warm worker processes with automatic fallback
/// and sampled fresh-process `eventHash` verification.
pub struct WarmWorkerPool {
    server_cmd: WorkerCommand,
    config: WarmWorkerPoolConfig,
    state: Mutex<PoolState>,
    cvar: Condvar,
    disabled: AtomicBool,
    warm_runs: AtomicUsize,
    fallback_runs: AtomicUsize,
    verified_samples: AtomicUsize,
    verification_mismatches: AtomicUsize,
}

impl WarmWorkerPool {
    /// Create a new warm worker pool for `server_cmd` with the given `config`.
    pub fn new(server_cmd: WorkerCommand, config: WarmWorkerPoolConfig) -> Self {
        Self {
            server_cmd,
            config,
            state: Mutex::new(PoolState {
                idle: Vec::new(),
                in_flight: 0,
            }),
            cvar: Condvar::new(),
            disabled: AtomicBool::new(false),
            warm_runs: AtomicUsize::new(0),
            fallback_runs: AtomicUsize::new(0),
            verified_samples: AtomicUsize::new(0),
            verification_mismatches: AtomicUsize::new(0),
        }
    }

    /// Return a snapshot of execution and verification statistics.
    pub fn stats(&self) -> WarmWorkerStats {
        WarmWorkerStats {
            warm_runs: self.warm_runs.load(Ordering::Relaxed),
            fallback_runs: self.fallback_runs.load(Ordering::Relaxed),
            verified_samples: self.verified_samples.load(Ordering::Relaxed),
            verification_mismatches: self.verification_mismatches.load(Ordering::Relaxed),
        }
    }

    /// Returns `true` if the pool has been disabled (e.g. after a verification mismatch).
    pub fn is_disabled(&self) -> bool {
        self.disabled.load(Ordering::Acquire)
    }

    fn disable(&self) {
        self.disabled.store(true, Ordering::Release);
        let drained = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let clients = std::mem::take(&mut guard.idle);
            self.cvar.notify_all();
            clients
        };
        drop(drained);
    }

    fn release_slot(&self, client: Option<WarmWorkerClient>) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.in_flight = guard.in_flight.saturating_sub(1);
        if let Some(c) = client {
            if !self.is_disabled() {
                guard.idle.push(c);
            }
        }
        self.cvar.notify_one();
    }

    fn checkout_client(&self) -> CheckoutOutcome {
        if self.config.max_workers == 0 || self.is_disabled() {
            return CheckoutOutcome::Fallback;
        }

        let should_spawn = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if self.is_disabled() {
                    return CheckoutOutcome::Fallback;
                }
                if let Some(client) = guard.idle.pop() {
                    guard.in_flight += 1;
                    return CheckoutOutcome::Client(client);
                }
                if guard.in_flight < self.config.max_workers {
                    guard.in_flight += 1;
                    break true;
                }
                guard = self.cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
        };

        if should_spawn {
            match WarmWorkerClient::spawn(&self.server_cmd) {
                Ok(client) => CheckoutOutcome::Client(client),
                Err(_) => {
                    self.release_slot(None);
                    CheckoutOutcome::Fallback
                }
            }
        } else {
            CheckoutOutcome::Fallback
        }
    }

    fn server_command_vec(&self) -> Vec<String> {
        let mut cmd = Vec::with_capacity(1 + self.server_cmd.args.len());
        cmd.push(self.server_cmd.program.clone());
        cmd.extend(self.server_cmd.args.iter().cloned());
        cmd
    }

    /// Execute a single run via the warm worker pool, checking `ResultCache` first,
    /// falling back to a fresh process on failure, and running sampled verification.
    pub fn execute_run(
        &self,
        store: &RunStore,
        adapter: &dyn WorkerAdapter,
        req: &RunRequest,
        run_index: usize,
    ) -> Result<SingleRunOutcome> {
        let (cache_info, cached_hit) = check_result_cache(store, req)?;
        if let Some(outcome) = cached_hit {
            return Ok(outcome);
        }

        let mut client = match self.checkout_client() {
            CheckoutOutcome::Client(c) => c,
            CheckoutOutcome::Fallback => {
                self.fallback_runs.fetch_add(1, Ordering::Relaxed);
                return execute_single_run_detailed(store, adapter, req);
            }
        };

        let prepared = match prepare_run(store, req) {
            Ok(p) => p,
            Err(e) => {
                self.release_slot(Some(client));
                return Err(e);
            }
        };

        let env = build_worker_env_map(req, &self.server_cmd.env);
        let started_at_utc = Utc::now().to_rfc3339();
        let timer = Instant::now();

        let worker_result = match client.run(&prepared.worker_config, &env) {
            Ok(res) => res,
            Err(_) => {
                drop(client);
                self.release_slot(None);
                let _ = store.delete_run(&prepared.run_id);
                self.fallback_runs.fetch_add(1, Ordering::Relaxed);
                return execute_single_run_detailed(store, adapter, req);
            }
        };
        let duration_ms = timer.elapsed().as_millis() as u64;
        self.release_slot(Some(client));
        self.warm_runs.fetch_add(1, Ordering::Relaxed);

        let is_non_pass =
            worker_result.status != RunStatus::Pass || worker_result.failure.is_some();
        let interval_due = self
            .config
            .verify_sample_interval
            .is_some_and(|n| n > 0 && run_index > 0 && run_index % n == 0);
        let should_verify = interval_due || is_non_pass;

        let had_unmanaged_flag = worker_result.had_unmanaged;
        let had_external_io_flag = worker_result.had_external_io;

        // Defer caching until after sampled verification succeeds.
        let deferred_cache = if should_verify { None } else { cache_info.clone() };
        let warm_outcome = finalize_worker_run(
            store,
            req,
            prepared,
            self.server_command_vec(),
            started_at_utc,
            duration_ms,
            worker_result,
            deferred_cache,
        )?;

        if !should_verify {
            return Ok(warm_outcome);
        }

        let mut verify_req = req.clone();
        verify_req.pass_fast = false;
        verify_req.no_cache = true;
        let fresh_outcome = execute_single_run_detailed(store, adapter, &verify_req)?;

        if fresh_outcome.record.status == warm_outcome.record.status
            && fresh_outcome.record.event_hash == warm_outcome.record.event_hash
        {
            self.verified_samples.fetch_add(1, Ordering::Relaxed);
            let _ = store.delete_run(&fresh_outcome.record.run_id);

            if let Some((cache, cache_key)) = cache_info {
                if is_clean_deterministic_pass(
                    warm_outcome.record.status,
                    warm_outcome.record.failure.is_some(),
                    &warm_outcome.record.event_hash,
                    None,
                    had_unmanaged_flag,
                    had_external_io_flag,
                ) {
                    let entry = CachedPassResult {
                        format_version: CACHE_FORMAT_VERSION,
                        cache_key,
                        event_hash: warm_outcome.record.event_hash.clone(),
                        event_count: warm_outcome.record.event_count,
                        steps: warm_outcome.record.steps,
                        virtual_time_ns: warm_outcome.record.virtual_time_ns,
                        first_concurrent_step: warm_outcome
                            .first_concurrent_step
                            .or(fresh_outcome.first_concurrent_step),
                        last_concurrent_step: warm_outcome
                            .last_concurrent_step
                            .or(fresh_outcome.last_concurrent_step),
                        conflict_sites: if warm_outcome.conflict_sites.is_empty() {
                            fresh_outcome.conflict_sites.clone()
                        } else {
                            warm_outcome.conflict_sites.clone()
                        },
                        cached_at_utc: Utc::now().to_rfc3339(),
                    };
                    let _ = cache.put(&entry);
                }
            }
            Ok(warm_outcome)
        } else {
            self.verification_mismatches.fetch_add(1, Ordering::Relaxed);
            self.disable();
            let _ = store.delete_run(&warm_outcome.record.run_id);
            Ok(fresh_outcome)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::compute_event_hash;
    use crate::runner::{execute_check_batch, RunMode};
    use crate::schema::{
        PerturbationConfig, RuntimeKind, StrategyKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE,
        DEFAULT_VIRTUAL_CPUS,
    };
    use std::fs;
    use std::path::Path;
    use tempfile::tempdir;

    fn sample_req(seed: u64) -> RunRequest {
        RunRequest {
            runtime: RuntimeKind::Python,
            target: "app.py::test_warm".to_string(),
            mode: RunMode::Check,
            strategy: StrategyKind::Pct,
            seed,
            depth: 3,
            max_steps: 100,
            timeout_virtual_ns: 1_000_000_000,
            debug: false,
            inputs_hash: "sha256:warm_inputs".to_string(),
            runtime_version: "3.12.0".to_string(),
            unmanaged_block_ms: 2000,
            target_kind: "pytest".to_string(),
            preempt_on: "line".to_string(),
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
        }
    }

    fn python_bin() -> Option<String> {
        for cand in ["python3", "python"] {
            if Command::new(cand).arg("--version").output().is_ok() {
                return Some(cand.to_string());
            }
        }
        None
    }

    struct MockWarmAdapter {
        python: String,
        server_script: String,
        oneshot_script: String,
        enable_server: bool,
    }

    impl WorkerAdapter for MockWarmAdapter {
        fn build_command(
            &self,
            _req: &RunRequest,
            _run_dir: &Path,
            _config_path: &Path,
        ) -> Result<WorkerCommand> {
            Ok(WorkerCommand {
                program: self.python.clone(),
                args: vec!["-c".to_string(), self.oneshot_script.clone()],
                env: Vec::new(),
                cwd: None,
            })
        }

        fn build_server_command(&self, _req: &RunRequest) -> Result<Option<WorkerCommand>> {
            if !self.enable_server {
                return Ok(None);
            }
            Ok(Some(WorkerCommand {
                program: self.python.clone(),
                args: vec!["-u".to_string(), "-c".to_string(), self.server_script.clone()],
                env: Vec::new(),
                cwd: None,
            }))
        }
    }

    fn standard_oneshot_script() -> String {
        r#"
import json, os, pathlib, hashlib

cfg = json.loads(pathlib.Path(os.environ["REWIND_CONFIG"]).read_text())
run_dir = pathlib.Path(cfg["runDir"])
ev = json.dumps({"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}, separators=(",", ":")) + "\n"
h = "sha256:" + hashlib.sha256(ev.encode("utf-8")).hexdigest()
(run_dir / "events.jsonl").write_text(ev, encoding="utf-8")
(run_dir / ".worker_result.json").write_text(json.dumps({
    "status": "pass",
    "exitCode": 0,
    "steps": 1,
    "virtualTimeNs": 0,
    "eventCount": 1,
    "eventHash": h,
    "failure": None,
}), encoding="utf-8")
"#
        .to_string()
    }

    #[test]
    fn warm_worker_request_serializes_with_op_tag() {
        let req = WarmWorkerRequest::Ping;
        assert_eq!(serde_json::to_string(&req).unwrap(), r#"{"op":"ping"}"#);

        let shutdown = WarmWorkerRequest::Shutdown;
        assert_eq!(
            serde_json::to_string(&shutdown).unwrap(),
            r#"{"op":"shutdown"}"#
        );

        let mut env = BTreeMap::new();
        env.insert("TZ".to_string(), "UTC".to_string());
        let cfg = WorkerConfig {
            run_id: "r1".to_string(),
            run_dir: "/tmp/r1".to_string(),
            mode: "run".to_string(),
            strategy: StrategyKind::Pct,
            seed: 1,
            depth: 3,
            max_steps: 100,
            timeout_virtual_ns: 1000,
            fork_from_step: None,
            parent_schedule_path: None,
            parent_events_path: None,
            target: "t".to_string(),
            target_kind: "pytest".to_string(),
            preempt_on: "line".to_string(),
            debug: false,
            unmanaged_block_ms: 2000,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".to_string(),
            virtual_cpus: 4,
            timezone: "UTC".to_string(),
            locale: "ROOT".to_string(),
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
            pass_fast: true,
            first_concurrent_step: Some(2),
            last_concurrent_step: Some(8),
            pct_horizon: Some(10),
            conflict_sites: vec!["L1".to_string()],
        };
        let run_req = WarmWorkerRequest::Run { config: cfg, env };
        let val = serde_json::to_value(&run_req).unwrap();
        assert_eq!(val["op"], "run");
        assert_eq!(val["config"]["runId"], "r1");
        assert_eq!(val["config"]["passFast"], true);
        assert_eq!(val["env"]["TZ"], "UTC");
    }

    #[test]
    fn warm_worker_pool_reuses_persistent_server_process_across_seeds() {
        let Some(py) = python_bin() else {
            return;
        };
        let dir = tempdir().unwrap();
        let pid_log = dir.path().join("pids.log");
        let pid_log_str = pid_log.to_string_lossy().replace('\\', "\\\\");
        let server_script = format!(
            r#"
import sys, json, pathlib, os, hashlib

pid_log = pathlib.Path("{pid_log_str}")
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    op = msg.get("op")
    if op == "ping":
        print(json.dumps({{"op": "pong"}}), flush=True)
    elif op == "run":
        with pid_log.open("a") as f:
            f.write(f"{{os.getpid()}}\n")
        cfg = msg["config"]
        run_dir = pathlib.Path(cfg["runDir"])
        ev = json.dumps({{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}}, separators=(",", ":")) + "\n"
        h = "sha256:" + hashlib.sha256(ev.encode("utf-8")).hexdigest()
        if not cfg.get("passFast", False):
            (run_dir / "events.jsonl").write_text(ev, encoding="utf-8")
        res = {{
            "status": "pass",
            "exitCode": 0,
            "steps": 1,
            "virtualTimeNs": 0,
            "eventCount": 1,
            "eventHash": h,
            "failure": None,
        }}
        if cfg["seed"] % 2 == 0:
            print(json.dumps(res), flush=True)
        else:
            print(json.dumps({{"op": "result", "result": res}}), flush=True)
    elif op == "shutdown":
        break
"#
        );

        let store = RunStore::new(dir.path().join("runs"));
        let adapter = MockWarmAdapter {
            python: py,
            server_script,
            oneshot_script: standard_oneshot_script(),
            enable_server: true,
        };

        let server_cmd = adapter.build_server_command(&sample_req(0)).unwrap().unwrap();
        let pool = WarmWorkerPool::new(
            server_cmd,
            WarmWorkerPoolConfig {
                max_workers: 1,
                verify_sample_interval: None,
            },
        );

        for idx in 0..5 {
            let mut req = sample_req(idx as u64);
            req.pass_fast = idx > 0;
            req.no_cache = true;
            let outcome = pool.execute_run(&store, &adapter, &req, idx).unwrap();
            assert_eq!(outcome.record.status, RunStatus::Pass);
            assert_eq!(outcome.record.event_count, 1);
            assert!(!outcome.cache_hit);
        }

        let stats = pool.stats();
        assert_eq!(stats.warm_runs, 5);
        assert_eq!(stats.fallback_runs, 0);

        let pids: Vec<String> = fs::read_to_string(&pid_log)
            .unwrap()
            .lines()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(pids.len(), 5);
        assert!(
            pids.windows(2).all(|w| w[0] == w[1]),
            "expected all 5 seeds to reuse one server PID, got {pids:?}"
        );
    }

    #[test]
    fn warm_worker_pool_falls_back_on_crash_or_unavailable_server() {
        let Some(py) = python_bin() else {
            return;
        };
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        // Case 1: server crashes mid-run on seed 1
        let crash_server = r#"
import sys, json, pathlib, hashlib
for line in sys.stdin:
    msg = json.loads(line.strip())
    if msg["op"] == "ping":
        print(json.dumps({"ok": True}), flush=True)
    elif msg["op"] == "run":
        if msg["config"]["seed"] == 1:
            sys.exit(2)
        run_dir = pathlib.Path(msg["config"]["runDir"])
        ev = json.dumps({"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}, separators=(",", ":")) + "\n"
        h = "sha256:" + hashlib.sha256(ev.encode("utf-8")).hexdigest()
        (run_dir / "events.jsonl").write_text(ev, encoding="utf-8")
        print(json.dumps({"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"eventCount":1,"eventHash":h,"failure":None}), flush=True)
    elif msg["op"] == "shutdown":
        break
"#
        .to_string();

        let adapter = MockWarmAdapter {
            python: py.clone(),
            server_script: crash_server,
            oneshot_script: standard_oneshot_script(),
            enable_server: true,
        };
        let server_cmd = adapter.build_server_command(&sample_req(0)).unwrap().unwrap();
        let pool = WarmWorkerPool::new(
            server_cmd,
            WarmWorkerPoolConfig {
                max_workers: 1,
                verify_sample_interval: None,
            },
        );

        let out0 = pool.execute_run(&store, &adapter, &sample_req(0), 0).unwrap();
        assert_eq!(out0.record.status, RunStatus::Pass);
        let out1 = pool.execute_run(&store, &adapter, &sample_req(1), 1).unwrap();
        assert_eq!(out1.record.status, RunStatus::Pass);
        let out2 = pool.execute_run(&store, &adapter, &sample_req(2), 2).unwrap();
        assert_eq!(out2.record.status, RunStatus::Pass);

        let stats = pool.stats();
        assert_eq!(stats.warm_runs, 2);
        assert_eq!(stats.fallback_runs, 1);
        assert!(!pool.is_disabled());

        // Case 2: unavailable server binary falls back cleanly
        let broken_cmd = WorkerCommand {
            program: "/nonexistent/rewind-warm-server-binary".to_string(),
            args: Vec::new(),
            env: Vec::new(),
            cwd: None,
        };
        let broken_pool = WarmWorkerPool::new(broken_cmd, WarmWorkerPoolConfig::default());
        let mut req3 = sample_req(3);
        req3.no_cache = true;
        let out3 = broken_pool.execute_run(&store, &adapter, &req3, 0).unwrap();
        assert_eq!(out3.record.status, RunStatus::Pass);
        assert_eq!(broken_pool.stats().fallback_runs, 1);
    }

    #[test]
    fn warm_worker_pool_sampled_verification_passes_and_disables_on_mismatch() {
        let Some(py) = python_bin() else {
            return;
        };

        // Part A: Matching eventHash passes sampled verification
        {
            let dir = tempdir().unwrap();
            let store = RunStore::new(dir.path().join("runs"));
            let matching_server = r#"
import sys, json, hashlib
for line in sys.stdin:
    msg = json.loads(line.strip())
    if msg["op"] == "ping":
        print(json.dumps({"op": "ready"}), flush=True)
    elif msg["op"] == "run":
        ev = json.dumps({"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}, separators=(",", ":")) + "\n"
        h = "sha256:" + hashlib.sha256(ev.encode("utf-8")).hexdigest()
        print(json.dumps({"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"eventCount":1,"eventHash":h,"failure":None}), flush=True)
    elif msg["op"] == "shutdown":
        break
"#
            .to_string();

            let adapter = MockWarmAdapter {
                python: py.clone(),
                server_script: matching_server,
                oneshot_script: standard_oneshot_script(),
                enable_server: true,
            };
            let server_cmd = adapter.build_server_command(&sample_req(0)).unwrap().unwrap();
            let pool = WarmWorkerPool::new(
                server_cmd,
                WarmWorkerPoolConfig {
                    max_workers: 1,
                    verify_sample_interval: Some(2),
                },
            );

            for idx in 0..5 {
                let mut req = sample_req(idx as u64);
                req.pass_fast = true;
                req.no_cache = true;
                let out = pool.execute_run(&store, &adapter, &req, idx).unwrap();
                assert_eq!(out.record.status, RunStatus::Pass);
            }

            let stats = pool.stats();
            assert_eq!(stats.warm_runs, 5);
            // idx=2 and idx=4 trigger sampled verification (idx=0 never triggers)
            assert_eq!(stats.verified_samples, 2);
            assert_eq!(stats.verification_mismatches, 0);
            assert!(!pool.is_disabled());
        }

        // Part B: Divergent eventHash disables pool, discards warm run dir, returns fresh outcome
        {
            let dir = tempdir().unwrap();
            let store = RunStore::new(dir.path().join("runs"));
            let bogus_hash = compute_event_hash(b"bogus");
            let divergent_server = format!(
                r#"
import sys, json
for line in sys.stdin:
    msg = json.loads(line.strip())
    if msg["op"] == "ping":
        print(json.dumps({{"op": "pong"}}), flush=True)
    elif msg["op"] == "run":
        print(json.dumps({{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"eventCount":1,"eventHash":"{bogus_hash}","failure":None}}), flush=True)
    elif msg["op"] == "shutdown":
        break
"#
            );

            let adapter = MockWarmAdapter {
                python: py,
                server_script: divergent_server,
                oneshot_script: standard_oneshot_script(),
                enable_server: true,
            };
            let server_cmd = adapter.build_server_command(&sample_req(0)).unwrap().unwrap();
            let pool = WarmWorkerPool::new(
                server_cmd,
                WarmWorkerPoolConfig {
                    max_workers: 1,
                    verify_sample_interval: Some(2),
                },
            );

            // idx=0, 1 run warm; idx=2 triggers sampled verification and detects mismatch
            for idx in 0..4 {
                let mut req = sample_req(idx as u64);
                req.pass_fast = true;
                req.no_cache = true;
                let out = pool.execute_run(&store, &adapter, &req, idx).unwrap();
                assert_eq!(out.record.status, RunStatus::Pass);
                if idx >= 2 {
                    assert_ne!(
                        out.record.event_hash, bogus_hash,
                        "expected fresh process event_hash on mismatch/fallback at idx={idx}"
                    );
                }
            }

            let stats = pool.stats();
            assert_eq!(stats.verification_mismatches, 1);
            assert!(pool.is_disabled());
            // idx=3 ran via fallback after pool was disabled
            assert_eq!(stats.fallback_runs, 1);
            // Warm run dir at idx=2 must have been discarded, leaving 4 run records total
            let listed = store.list_runs(None, None, 20).unwrap();
            assert_eq!(listed.len(), 4);
        }
    }

    #[test]
    fn execute_check_batch_automatically_uses_warm_server_when_available() {
        let Some(py) = python_bin() else {
            return;
        };
        let dir = tempdir().unwrap();
        let pid_log = dir.path().join("batch_pids.log");
        let pid_log_str = pid_log.to_string_lossy().replace('\\', "\\\\");
        let server_script = format!(
            r#"
import sys, json, pathlib, os, hashlib
pid_log = pathlib.Path("{pid_log_str}")
for line in sys.stdin:
    msg = json.loads(line.strip())
    if msg["op"] == "ping":
        print(json.dumps({{"op": "pong"}}), flush=True)
    elif msg["op"] == "run":
        with pid_log.open("a") as f:
            f.write(f"{{os.getpid()}}\n")
        cfg = msg["config"]
        run_dir = pathlib.Path(cfg["runDir"])
        ev = json.dumps({{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}}, separators=(",", ":")) + "\n"
        h = "sha256:" + hashlib.sha256(ev.encode("utf-8")).hexdigest()
        if not cfg.get("passFast", False):
            (run_dir / "events.jsonl").write_text(ev, encoding="utf-8")
        print(json.dumps({{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"eventCount":1,"eventHash":h,"failure":None}}), flush=True)
    elif msg["op"] == "shutdown":
        break
"#
        );

        let store = RunStore::new(dir.path().join("runs"));
        let adapter = MockWarmAdapter {
            python: py,
            server_script,
            oneshot_script: standard_oneshot_script(),
            enable_server: true,
        };
        let mut req = sample_req(0);
        req.no_cache = true;
        let batch = execute_check_batch(&store, &adapter, &req, 4, Some(1), 1).unwrap();
        assert_eq!(batch.records.len(), 4);
        assert!(batch.failed_runs.is_empty());

        let pids: Vec<String> = fs::read_to_string(&pid_log)
            .unwrap()
            .lines()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(pids.len(), 4);
        assert!(pids.windows(2).all(|w| w[0] == w[1]));
    }
}
