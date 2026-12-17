use crate::cache::{admit_pass, PassEvidence};
use crate::prng::SplitMix64;
use crate::runner::{
    apply_adapter_policy_to_request, build_worker_env_map_for_config,
    check_warm_result_cache_with_policy, effective_wall_timeout_ms,
    execute_single_run_with_options, finalize_worker_run, is_watchdog_wall_timeout_exit,
    persist_effective_launch_policy, prepare_run_with_port_range_and_policy,
    resolve_ambient_execution_overrides, resolve_effective_port_range, wall_timeout_ms_from_env,
    watchdog_kill_grace_ms, worker_command_fingerprint, ChildKillGuard, PortRange, RunRequest,
    SingleRunOutcome, WorkerAdapter, WorkerCommand,
};
use crate::schema::{
    FailureInfo, RunStatus, WorkerConfig, WorkerResult, DEFAULT_WALL_TIMEOUT_MS,
};
use crate::store::RunStore;
use anyhow::{bail, Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Newline-delimited JSON-RPC request sent to a persistent warm worker process.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum WarmWorkerRequest {
    Ping {
        #[serde(rename = "requestId", skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
    },
    Run {
        #[serde(rename = "requestId", skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        config: WorkerConfig,
        env: BTreeMap<String, String>,
    },
    Shutdown,
}

static REQUEST_ID_SEQ: AtomicU64 = AtomicU64::new(1);

fn generate_request_id() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};

    let seq = REQUEST_ID_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut h1 = RandomState::new().build_hasher();
    h1.write_u64(seq);
    h1.write_u32(std::process::id());
    let mut h2 = RandomState::new().build_hasher();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    h2.write_u64(nanos ^ seq.rotate_left(17));
    let w0 = SplitMix64::new(h1.finish()).next_u64();
    let w1 = SplitMix64::new(h2.finish()).next_u64();
    format!("{w0:016x}{w1:016x}-{seq:x}")
}

/// Configuration for [`WarmWorkerPool`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WarmWorkerPoolConfig {
    pub max_workers: usize,
    pub verify_sample_interval: Option<usize>,
    pub wall_timeout_ms: u64,
    pub verify_non_pass: bool,
    /// Accept legacy handshake replies (`"ready"`, `{"op":"ready"}`, `{"ok":true}`) when explicitly enabled.
    pub allow_legacy_handshake: bool,
    /// Require the `pong` response to echo the `ping` `requestId` nonce.
    pub require_ping_request_id: bool,
}

impl Default for WarmWorkerPoolConfig {
    fn default() -> Self {
        Self {
            max_workers: 4,
            verify_sample_interval: Some(20),
            wall_timeout_ms: DEFAULT_WALL_TIMEOUT_MS,
            verify_non_pass: true,
            allow_legacy_handshake: false,
            require_ping_request_id: false,
        }
    }
}

/// Error returned by [`WarmWorkerClient::run_with_timeout`] distinguishing wall-clock
/// timeouts from transport/protocol failures.
#[derive(Debug)]
pub enum WarmRunError {
    Timeout(u64),
    Transport(anyhow::Error),
}

impl fmt::Display for WarmRunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WarmRunError::Timeout(ms) => {
                write!(f, "warm worker exceeded wall-clock timeout of {ms}ms")
            }
            WarmRunError::Transport(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for WarmRunError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            WarmRunError::Timeout(_) => None,
            WarmRunError::Transport(err) => Some(err.as_ref()),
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
    /// Worker processes killed instead of reused because a run left them unfit (see `retire_reasons`).
    pub retired_workers: usize,
    /// Retirements by reason code (the part of `retireReason` before the first `:`).
    pub retire_reasons: BTreeMap<String, usize>,
    /// First reason warm execution fell back to one-shot workers, if any.
    pub fallback_reason: Option<String>,
}

/// Sidecar written into the run directory of the run after which a warm worker was retired.
pub const WORKER_LIFECYCLE_FILE: &str = "worker_lifecycle.json";

/// Worker-lifecycle facts carried on a warm `{"op":"result"}` line next to the `WorkerResult`.
///
/// Wire format (all optional, so older agents stay compatible): top-level `"reusable": bool`
/// (default `true`) and `"retireReason": string`; `"survivingThreads": [string]` at top level or
/// inside `result`. A `retireReason` without `reusable` means not reusable.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WarmRunLifecycle {
    pub reusable: bool,
    pub retire_reason: Option<String>,
    pub surviving_threads: Vec<String>,
}

impl WarmRunLifecycle {
    fn from_rpc(wrapper: &serde_json::Value, result: &serde_json::Value) -> Self {
        let retire_reason = wrapper
            .get("retireReason")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let reusable = wrapper
            .get("reusable")
            .and_then(|v| v.as_bool())
            .unwrap_or(retire_reason.is_none());
        let threads = wrapper
            .get("survivingThreads")
            .or_else(|| result.get("survivingThreads"))
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|s| s.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        Self {
            reusable,
            retire_reason,
            surviving_threads: threads,
        }
    }
}

/// A decoded warm run response: the result plus whether the worker may run another seed.
#[derive(Clone, Debug)]
pub struct WarmRunReply {
    pub result: WorkerResult,
    pub lifecycle: WarmRunLifecycle,
}

/// Reads `.worker_result.json` left by a warm worker that died or hung after finalizing the run.
/// Rejects files older than `not_before` (stale) and anything that does not parse (half-written).
fn read_completed_worker_result(
    path: &std::path::Path,
    not_before: std::time::SystemTime,
) -> Option<WorkerResult> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    if modified + Duration::from_secs(1) < not_before {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str::<WorkerResult>(&text).ok()
}

fn write_lifecycle_sidecar(run_dir: &std::path::Path, reason: &str, surviving_threads: &[String]) {
    let doc = serde_json::json!({
        "warm": true,
        "retired": true,
        "reason": reason,
        "survivingThreads": surviving_threads,
    });
    if let Ok(mut text) = serde_json::to_string_pretty(&doc) {
        text.push('\n');
        let _ = std::fs::write(run_dir.join(WORKER_LIFECYCLE_FILE), text);
    }
}

const MAX_SKIPPED_NOISE_LINES: usize = 5;
const MAX_SKIPPED_NOISE_SAMPLE_BYTES: usize = 256;
const MAX_STDOUT_LINE_BYTES: usize = 4 * 1024 * 1024;
const STDOUT_CHANNEL_CAPACITY: usize = 64;

#[derive(Debug, Clone, Eq, PartialEq)]
enum StdoutFrame {
    Line(String),
    OversizedNoise { byte_len: usize, preview: String },
    OversizedProtocol { byte_len: usize, preview: String },
    Eof,
}

enum StdoutLine {
    Line(String),
    OversizedNoise(String),
}

#[cfg(test)]
fn is_valid_ping_json(val: &serde_json::Value) -> bool {
    is_valid_ping_json_with_legacy(val, false)
}

fn is_valid_ping_json_with_legacy(val: &serde_json::Value, allow_legacy: bool) -> bool {
    if val.get("ok").and_then(|v| v.as_bool()) == Some(false) {
        return false;
    }
    let op_is_pong = val
        .get("op")
        .and_then(|v| v.as_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("pong"));
    let type_is_pong = val
        .get("type")
        .and_then(|v| v.as_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("pong"));
    if op_is_pong || type_is_pong {
        return true;
    }
    if !allow_legacy {
        return false;
    }
    val.get("ok").and_then(|v| v.as_bool()) == Some(true)
        || val
            .get("op")
            .and_then(|v| v.as_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("ready"))
        || val.get("status").and_then(|v| v.as_str()).is_some_and(|s| {
            s.eq_ignore_ascii_case("pong")
                || s.eq_ignore_ascii_case("ready")
                || s.eq_ignore_ascii_case("ok")
        })
}

fn worker_cmd_env_value<'a>(cmd: &'a WorkerCommand, key: &str) -> Option<&'a str> {
    cmd.env
        .iter()
        .rev()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

fn is_python_fork_server_command(cmd_spec: &WorkerCommand) -> bool {
    cmd_spec
        .args
        .windows(2)
        .any(|w| w[0] == "-m" && w[1] == "rewindpy.fork_server")
        || cmd_spec
            .args
            .iter()
            .any(|a| a == "rewindpy.fork_server" || a.ends_with("fork_server.py"))
}

fn is_jvm_warm_server_command(cmd_spec: &WorkerCommand) -> bool {
    cmd_spec
        .args
        .iter()
        .any(|a| a == "dev.rewind.agent.RewindRunner")
        && (cmd_spec.args.iter().any(|a| a == "--server")
            || cmd_spec.env.iter().any(|(k, v)| {
                (k == "REWIND_WARM_WORKER" || k == "REWIND_JVM_WARM_WORKER")
                    && (v == "1" || v.eq_ignore_ascii_case("true"))
            }))
}

fn join_thread_bounded(handle: JoinHandle<()>, timeout: Duration) {
    let deadline = Instant::now().checked_add(timeout);
    while !handle.is_finished() && deadline.is_some_and(|d| Instant::now() < d) {
        std::thread::sleep(Duration::from_millis(2));
    }
    if handle.is_finished() {
        let _ = handle.join();
    }
}

struct StdinWriteMsg {
    bytes: Vec<u8>,
    ack: mpsc::SyncSender<std::io::Result<()>>,
}

fn is_protocol_error_json(val: &serde_json::Value) -> bool {
    val.get("op")
        .and_then(|v| v.as_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("error"))
        || val.get("ok").and_then(|v| v.as_bool()) == Some(false)
}

fn truncate_utf8_preview(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &s[..end])
}

fn trim_ascii_start_bytes(bytes: &[u8]) -> &[u8] {
    let mut idx = 0;
    while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
        idx += 1;
    }
    &bytes[idx..]
}

fn read_bounded_stdout_frame<R: BufRead>(
    reader: &mut R,
    max_line_bytes: usize,
) -> std::io::Result<StdoutFrame> {
    let mut buf: Vec<u8> = Vec::new();
    let mut total_bytes: usize = 0;
    let mut oversized = false;
    let mut oversized_is_json = false;
    let mut oversized_preview = String::new();

    loop {
        loop {
            let chunk = match reader.fill_buf() {
                Ok(c) => c,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if chunk.is_empty() {
                if total_bytes == 0 {
                    return Ok(StdoutFrame::Eof);
                }
                break;
            }
            let nl_pos = chunk.iter().position(|&b| b == b'\n');
            let slice = match nl_pos {
                Some(pos) => &chunk[..pos],
                None => chunk,
            };
            total_bytes = total_bytes.saturating_add(slice.len());
            if !oversized {
                let effective = if buf.is_empty() {
                    trim_ascii_start_bytes(slice)
                } else {
                    slice
                };
                if total_bytes <= max_line_bytes {
                    buf.extend_from_slice(effective);
                } else {
                    let take = max_line_bytes.saturating_sub(buf.len()).min(effective.len());
                    buf.extend_from_slice(&effective[..take]);
                    oversized = true;
                    let trimmed_start = trim_ascii_start_bytes(&buf);
                    oversized_is_json = trimmed_start.first() == Some(&b'{');
                    let lossy = String::from_utf8_lossy(trimmed_start);
                    oversized_preview = truncate_utf8_preview(&lossy, MAX_SKIPPED_NOISE_SAMPLE_BYTES);
                    buf = Vec::new();
                }
            }
            let consume_len = match nl_pos {
                Some(pos) => pos + 1,
                None => chunk.len(),
            };
            reader.consume(consume_len);
            if nl_pos.is_some() {
                break;
            }
        }

        if oversized {
            return Ok(if oversized_is_json {
                StdoutFrame::OversizedProtocol {
                    byte_len: total_bytes,
                    preview: oversized_preview,
                }
            } else {
                StdoutFrame::OversizedNoise {
                    byte_len: total_bytes,
                    preview: oversized_preview,
                }
            });
        }

        let raw = String::from_utf8(std::mem::take(&mut buf))
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Ok(StdoutFrame::Line(trimmed.to_string()));
        }
        total_bytes = 0;
    }
}

fn push_skipped_noise(skipped_lines: &mut Vec<String>, line: &str) {
    if skipped_lines.len() < MAX_SKIPPED_NOISE_LINES {
        skipped_lines.push(truncate_utf8_preview(line, MAX_SKIPPED_NOISE_SAMPLE_BYTES));
    }
}

fn format_skipped_noise(skipped_lines: &[String]) -> String {
    if skipped_lines.is_empty() {
        String::new()
    } else {
        format!(" (skipped stdout sample: {})", skipped_lines.join(" | "))
    }
}

/// Client managing a single persistent warm worker process over stdin/stdout JSON lines.
pub struct WarmWorkerClient {
    guard: ChildKillGuard,
    stdin_tx: Option<mpsc::SyncSender<StdinWriteMsg>>,
    writer_thread: Option<JoinHandle<()>>,
    stdout_rx: Option<mpsc::Receiver<std::io::Result<StdoutFrame>>>,
    reader_thread: Option<JoinHandle<()>>,
    wall_timeout_ms: u64,
    supports_request_id: bool,
    allow_legacy_handshake: bool,
    require_ping_request_id: bool,
    cmd_python_hash_seed: Option<String>,
    reported_python_hash_seed: Option<Option<String>>,
}

impl WarmWorkerClient {
    /// Spawn a persistent warm worker from `cmd_spec` and perform the `ping` handshake.
    pub fn spawn(cmd_spec: &WorkerCommand) -> Result<Self> {
        Self::spawn_with_timeout(cmd_spec, wall_timeout_ms_from_env())
    }

    /// Spawn a persistent warm worker from `cmd_spec` with an explicit wall-clock timeout.
    pub fn spawn_with_timeout(cmd_spec: &WorkerCommand, wall_timeout_ms: u64) -> Result<Self> {
        Self::spawn_with_handshake(
            cmd_spec,
            wall_timeout_ms,
            false,
            is_jvm_warm_server_command(cmd_spec),
        )
    }

    /// Spawn a persistent warm worker with explicit handshake options (`allow_legacy_handshake`,
    /// `require_ping_request_id`).
    pub fn spawn_with_handshake(
        cmd_spec: &WorkerCommand,
        wall_timeout_ms: u64,
        allow_legacy_handshake: bool,
        require_ping_request_id: bool,
    ) -> Result<Self> {
        let effective_timeout_ms = effective_wall_timeout_ms(wall_timeout_ms);
        let mut cmd = Command::new(&cmd_spec.program);
        cmd.args(&cmd_spec.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(cwd) = &cmd_spec.cwd {
            cmd.current_dir(cwd);
        }
        let has_parent_pid = cmd_spec.env.iter().any(|(k, _)| k == "REWIND_PARENT_PID");
        let has_wall_timeout = cmd_spec
            .env
            .iter()
            .any(|(k, _)| k == "REWIND_WALL_TIMEOUT_MS");
        if !has_parent_pid {
            cmd.env("REWIND_PARENT_PID", std::process::id().to_string());
        }
        if !has_wall_timeout {
            cmd.env("REWIND_WALL_TIMEOUT_MS", effective_timeout_ms.to_string());
        }
        for (k, v) in &cmd_spec.env {
            cmd.env(k, v);
        }
        // A2:WARM-11: like the fresh path, each warm worker leads its own process group. Its in-JVM orphan
        // scan then only ever sees its own descendants (never sibling workers or the CLI), and
        // ChildKillGuard::kill_and_reap's kill(-pid) reaches the worker's descendants. CLI death is still
        // detected by the worker's REWIND_PARENT_PID guard and stdin EOF, not by group signals.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn warm worker '{}'", cmd_spec.program))?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let guard = ChildKillGuard::from_group_leader(child);
        let stdin = stdin.context("warm worker stdin was not piped")?;
        let stdout = stdout.context("warm worker stdout was not piped")?;

        let (stdin_tx, stdin_rx) = mpsc::sync_channel::<StdinWriteMsg>(1);
        let writer_thread = std::thread::spawn(move || {
            let mut stdin = stdin;
            while let Ok(msg) = stdin_rx.recv() {
                let res = stdin.write_all(&msg.bytes).and_then(|_| stdin.flush());
                let failed = res.is_err();
                let _ = msg.ack.send(res);
                if failed {
                    break;
                }
            }
            drop(stdin);
        });

        let (tx, rx) = mpsc::sync_channel::<std::io::Result<StdoutFrame>>(STDOUT_CHANNEL_CAPACITY);
        let reader_thread = std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                match read_bounded_stdout_frame(&mut reader, MAX_STDOUT_LINE_BYTES) {
                    Ok(StdoutFrame::Eof) => {
                        let _ = tx.send(Ok(StdoutFrame::Eof));
                        break;
                    }
                    Ok(frame) => {
                        if tx.send(Ok(frame)).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        break;
                    }
                }
            }
        });

        let mut client = Self {
            guard,
            stdin_tx: Some(stdin_tx),
            writer_thread: Some(writer_thread),
            stdout_rx: Some(rx),
            reader_thread: Some(reader_thread),
            wall_timeout_ms: effective_timeout_ms,
            supports_request_id: false,
            allow_legacy_handshake,
            require_ping_request_id,
            cmd_python_hash_seed: worker_cmd_env_value(cmd_spec, "PYTHONHASHSEED")
                .map(str::to_string),
            reported_python_hash_seed: None,
        };
        client.ping()?;
        Ok(client)
    }

    /// Whether the worker negotiated `requestId` framing (`agentProtocolVersion >= 2` or
    /// `supportsRequestId: true` in its `pong` response).
    pub fn supports_request_id(&self) -> bool {
        self.supports_request_id
    }

    /// Startup `PYTHONHASHSEED` reported by `pong["pythonHashSeed"]` (if key was present) or the
    /// spawn command's `PYTHONHASHSEED` env var.
    pub fn startup_python_hash_seed(&self) -> Option<&str> {
        match &self.reported_python_hash_seed {
            Some(opt) => opt.as_deref(),
            None => self.cmd_python_hash_seed.as_deref(),
        }
    }

    fn mismatches_python_hash_seed(&self, requested: Option<&str>) -> bool {
        let Some(expected) = requested else {
            return false;
        };
        if let Some(reported) = &self.reported_python_hash_seed {
            return reported.as_deref() != Some(expected);
        }
        if let Some(cmd_seed) = &self.cmd_python_hash_seed {
            return cmd_seed != expected;
        }
        false
    }

    fn send_request_with_deadline(
        &mut self,
        req: &WarmWorkerRequest,
        deadline: Instant,
        total_timeout: Duration,
    ) -> std::result::Result<(), WarmRunError> {
        let total_timeout_ms = total_timeout.as_millis().min(u64::MAX as u128) as u64;
        let remaining = match deadline.checked_duration_since(Instant::now()) {
            Some(rem) if !rem.is_zero() => rem,
            _ => {
                self.stdin_tx.take();
                self.guard.kill_and_reap();
                return Err(WarmRunError::Timeout(total_timeout_ms));
            }
        };
        let mut line = serde_json::to_string(req)
            .map_err(|e| WarmRunError::Transport(anyhow::Error::new(e)))?;
        line.push('\n');
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        let send_res = {
            let tx = self.stdin_tx.as_ref().ok_or_else(|| {
                WarmRunError::Transport(anyhow::anyhow!("warm worker stdin is closed"))
            })?;
            tx.try_send(StdinWriteMsg {
                bytes: line.into_bytes(),
                ack: ack_tx,
            })
        };
        match send_res {
            Ok(()) => {}
            Err(mpsc::TrySendError::Full(_)) => {
                self.stdin_tx.take();
                self.guard.kill_and_reap();
                return Err(WarmRunError::Transport(anyhow::anyhow!(
                    "warm worker stdin writer is busy"
                )));
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                self.stdin_tx.take();
                return Err(WarmRunError::Transport(anyhow::anyhow!(
                    "warm worker stdin is closed"
                )));
            }
        }
        match ack_rx.recv_timeout(remaining) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => {
                self.stdin_tx.take();
                Err(WarmRunError::Transport(
                    anyhow::Error::new(e).context("failed writing warm worker request"),
                ))
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.stdin_tx.take();
                self.guard.kill_and_reap();
                Err(WarmRunError::Timeout(total_timeout_ms))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.stdin_tx.take();
                Err(WarmRunError::Transport(anyhow::anyhow!(
                    "warm worker stdin writer disconnected"
                )))
            }
        }
    }

    fn read_next_stdout_line_timeout(
        &mut self,
        timeout: Duration,
    ) -> std::result::Result<StdoutLine, WarmRunError> {
        let recv_res = {
            let rx = self.stdout_rx.as_ref().ok_or_else(|| {
                WarmRunError::Transport(anyhow::anyhow!("warm worker stdout reader closed"))
            })?;
            rx.recv_timeout(timeout)
        };
        match recv_res {
            Ok(Ok(StdoutFrame::Line(line))) => Ok(StdoutLine::Line(line)),
            Ok(Ok(StdoutFrame::OversizedNoise { byte_len, preview })) => {
                Ok(StdoutLine::OversizedNoise(format!(
                    "<oversized non-JSON stdout line ({byte_len} bytes): {preview}>"
                )))
            }
            Ok(Ok(StdoutFrame::OversizedProtocol { byte_len, preview })) => {
                self.stdin_tx.take();
                self.guard.kill_and_reap();
                Err(WarmRunError::Transport(anyhow::anyhow!(
                    "warm worker emitted oversized malformed protocol frame ({byte_len} bytes > {MAX_STDOUT_LINE_BYTES} byte limit): {preview}"
                )))
            }
            Ok(Ok(StdoutFrame::Eof)) => Err(WarmRunError::Transport(anyhow::anyhow!(
                "warm worker closed stdout unexpectedly (EOF)"
            ))),
            Ok(Err(e)) => Err(WarmRunError::Transport(
                anyhow::Error::new(e).context("failed reading warm worker stdout"),
            )),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(WarmRunError::Transport(
                anyhow::anyhow!("warm worker stdout reader disconnected"),
            )),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.stdin_tx.take();
                self.guard.kill_and_reap();
                let timeout_ms = timeout.as_millis().min(u64::MAX as u128) as u64;
                Err(WarmRunError::Timeout(timeout_ms))
            }
        }
    }

    /// Send `{"op":"ping","requestId":...}` and validate the matching `pong` handshake reply.
    pub fn ping(&mut self) -> Result<()> {
        self.supports_request_id = false;
        self.reported_python_hash_seed = None;
        let ping_req_id = generate_request_id();
        let ping_timeout_ms = self
            .wall_timeout_ms
            .saturating_add(watchdog_kill_grace_ms(self.wall_timeout_ms));
        let timeout = Duration::from_millis(ping_timeout_ms);
        let Some(deadline) = Instant::now().checked_add(timeout) else {
            self.stdin_tx.take();
            self.guard.kill_and_reap();
            bail!(
                "warm worker ping timeout {}ms exceeds representable Instant deadline",
                ping_timeout_ms
            );
        };
        let mut skipped_lines: Vec<String> = Vec::new();
        if let Err(e) = self.send_request_with_deadline(
            &WarmWorkerRequest::Ping {
                request_id: Some(ping_req_id.clone()),
            },
            deadline,
            timeout,
        ) {
            return Err(anyhow::anyhow!("{e}"));
        }
        loop {
            let remaining = match deadline.checked_duration_since(Instant::now()) {
                Some(rem) if !rem.is_zero() => rem,
                _ => {
                    self.stdin_tx.take();
                    self.guard.kill_and_reap();
                    bail!(
                        "warm worker ping timed out after {}ms{}",
                        ping_timeout_ms,
                        format_skipped_noise(&skipped_lines)
                    );
                }
            };
            let line = match self.read_next_stdout_line_timeout(remaining) {
                Ok(StdoutLine::Line(l)) => l,
                Ok(StdoutLine::OversizedNoise(sample)) => {
                    push_skipped_noise(&mut skipped_lines, &sample);
                    continue;
                }
                Err(e) => {
                    return Err(anyhow::anyhow!(
                        "{e}{}",
                        format_skipped_noise(&skipped_lines)
                    ));
                }
            };
            if self.allow_legacy_handshake
                && (line.eq_ignore_ascii_case("pong") || line.eq_ignore_ascii_case("ready"))
            {
                return Ok(());
            }
            if line.starts_with('{') {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) {
                    if val.is_object() {
                        let has_req_id = val.get("requestId").is_some();
                        let echoed_id = val.get("requestId").and_then(|v| v.as_str());
                        if is_valid_ping_json_with_legacy(&val, self.allow_legacy_handshake) {
                            if has_req_id && echoed_id != Some(ping_req_id.as_str()) {
                                push_skipped_noise(&mut skipped_lines, &line);
                                continue;
                            }
                            if self.require_ping_request_id
                                && !self.allow_legacy_handshake
                                && echoed_id != Some(ping_req_id.as_str())
                            {
                                push_skipped_noise(&mut skipped_lines, &line);
                                continue;
                            }
                            let proto_ver = val
                                .get("agentProtocolVersion")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0);
                            let supports_req = val
                                .get("supportsRequestId")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                            self.supports_request_id = proto_ver >= 2 || supports_req;
                            self.reported_python_hash_seed = val.get("pythonHashSeed").map(|v| {
                                v.as_str()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_string)
                            });
                            return Ok(());
                        }
                        if is_protocol_error_json(&val) {
                            if has_req_id && echoed_id != Some(ping_req_id.as_str()) {
                                push_skipped_noise(&mut skipped_lines, &line);
                                continue;
                            }
                            self.stdin_tx.take();
                            self.guard.kill_and_reap();
                            bail!("unexpected warm worker ping response: {line}");
                        }
                    }
                }
            }
            push_skipped_noise(&mut skipped_lines, &line);
        }
    }

    /// Send a `Run` request and decode the resulting `WorkerResult` line with an explicit timeout.
    pub fn run_with_timeout(
        &mut self,
        config: &WorkerConfig,
        env: &BTreeMap<String, String>,
        timeout: Duration,
    ) -> std::result::Result<WorkerResult, WarmRunError> {
        self.run_reply(config, env, timeout).map(|r| r.result)
    }

    /// Like [`Self::run_with_timeout`], but also returns the worker's lifecycle verdict
    /// (whether the process is still fit to run another seed).
    pub fn run_reply(
        &mut self,
        config: &WorkerConfig,
        env: &BTreeMap<String, String>,
        timeout: Duration,
    ) -> std::result::Result<WarmRunReply, WarmRunError> {
        let Some(deadline) = Instant::now().checked_add(timeout) else {
            self.stdin_tx.take();
            self.guard.kill_and_reap();
            return Err(WarmRunError::Transport(anyhow::anyhow!(
                "warm worker run timeout {:?} exceeds representable Instant deadline",
                timeout
            )));
        };
        let req_id = generate_request_id();
        self.send_request_with_deadline(
            &WarmWorkerRequest::Run {
                request_id: Some(req_id.clone()),
                config: config.clone(),
                env: env.clone(),
            },
            deadline,
            timeout,
        )?;
        let mut skipped_lines: Vec<String> = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.stdin_tx.take();
                self.guard.kill_and_reap();
                return Err(WarmRunError::Timeout(
                    timeout.as_millis().min(u64::MAX as u128) as u64,
                ));
            }
            let line = match self.read_next_stdout_line_timeout(remaining) {
                Ok(StdoutLine::Line(l)) => l,
                Ok(StdoutLine::OversizedNoise(sample)) => {
                    push_skipped_noise(&mut skipped_lines, &sample);
                    continue;
                }
                Err(WarmRunError::Transport(err)) if !skipped_lines.is_empty() => {
                    return Err(WarmRunError::Transport(anyhow::anyhow!(
                        "{err}{}",
                        format_skipped_noise(&skipped_lines)
                    )));
                }
                Err(e) => return Err(e),
            };
            if !line.starts_with('{') {
                push_skipped_noise(&mut skipped_lines, &line);
                continue;
            }
            let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) else {
                push_skipped_noise(&mut skipped_lines, &line);
                continue;
            };
            if !val.is_object() {
                push_skipped_noise(&mut skipped_lines, &line);
                continue;
            }
            let has_req_id = val.get("requestId").is_some();
            let req_id_matches =
                val.get("requestId").and_then(|v| v.as_str()) == Some(req_id.as_str());
            if val
                .get("op")
                .and_then(|v| v.as_str())
                .is_some_and(|s| s.eq_ignore_ascii_case("result"))
            {
                if (self.supports_request_id || has_req_id) && !req_id_matches {
                    push_skipped_noise(&mut skipped_lines, &line);
                    continue;
                }
                if is_protocol_error_json(&val) {
                    return Err(WarmRunError::Transport(anyhow::anyhow!(
                        "warm worker returned error frame: {line}"
                    )));
                }
                let inner = val
                    .get("result")
                    .cloned()
                    .context("warm worker result wrapper missing 'result' field")
                    .map_err(WarmRunError::Transport)?;
                let lifecycle = WarmRunLifecycle::from_rpc(&val, &inner);
                let result = serde_json::from_value(inner)
                    .context("failed to decode wrapped WorkerResult")
                    .map_err(WarmRunError::Transport)?;
                return Ok(WarmRunReply { result, lifecycle });
            } else if is_protocol_error_json(&val) {
                if (self.supports_request_id || has_req_id) && !req_id_matches {
                    push_skipped_noise(&mut skipped_lines, &line);
                    continue;
                }
                return Err(WarmRunError::Transport(anyhow::anyhow!(
                    "warm worker returned error frame: {line}"
                )));
            } else if val.get("op").is_none()
                && val.get("status").and_then(|v| v.as_str()).is_some()
                && val.get("exitCode").is_some()
            {
                if has_req_id && !req_id_matches {
                    push_skipped_noise(&mut skipped_lines, &line);
                    continue;
                }
                if let Ok(result) = serde_json::from_value::<WorkerResult>(val.clone()) {
                    if self.supports_request_id {
                        return Err(WarmRunError::Transport(anyhow::anyhow!(
                            "warm worker advertising supportsRequestId returned bare unwrapped WorkerResult without 'op'/'requestId'"
                        )));
                    }
                    let lifecycle = WarmRunLifecycle::from_rpc(&val, &val);
                    return Ok(WarmRunReply { result, lifecycle });
                }
                push_skipped_noise(&mut skipped_lines, &line);
            } else {
                push_skipped_noise(&mut skipped_lines, &line);
            }
        }
    }

    /// Send a `Run` request and decode the resulting `WorkerResult` line.
    pub fn run(
        &mut self,
        config: &WorkerConfig,
        env: &BTreeMap<String, String>,
    ) -> Result<WorkerResult> {
        self.run_with_timeout(config, env, Duration::from_millis(self.wall_timeout_ms))
            .map_err(|e| anyhow::anyhow!("{e}"))
    }

    fn shutdown_inner(&mut self) {
        if self.guard.has_child() {
            if let Some(tx) = self.stdin_tx.take() {
                if let Ok(mut line) = serde_json::to_string(&WarmWorkerRequest::Shutdown) {
                    line.push('\n');
                    let (ack_tx, ack_rx) = mpsc::sync_channel(1);
                    if tx
                        .try_send(StdinWriteMsg {
                            bytes: line.into_bytes(),
                            ack: ack_tx,
                        })
                        .is_ok()
                    {
                        let _ = ack_rx.recv_timeout(Duration::from_millis(200));
                    }
                }
                drop(tx);
            }
            self.guard.close_stdin();

            let mut exited = false;
            for _ in 0..20 {
                match self.guard.try_wait() {
                    Ok(Some(_)) => {
                        exited = true;
                        break;
                    }
                    Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                    Err(_) => break,
                }
            }
            if !exited {
                self.guard.kill_and_reap();
            }
        } else {
            self.stdin_tx.take();
            self.guard.close_stdin();
        }
        self.stdout_rx.take();
        if let Some(handle) = self.writer_thread.take() {
            join_thread_bounded(handle, Duration::from_millis(500));
        }
        if let Some(handle) = self.reader_thread.take() {
            join_thread_bounded(handle, Duration::from_millis(500));
        }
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
    recorded_command: Vec<String>,
    config: WarmWorkerPoolConfig,
    state: Mutex<PoolState>,
    cvar: Condvar,
    disabled: AtomicBool,
    warm_runs: AtomicUsize,
    fallback_runs: AtomicUsize,
    verified_samples: AtomicUsize,
    verification_mismatches: AtomicUsize,
    retired_workers: AtomicUsize,
    retire_reasons: Mutex<BTreeMap<String, usize>>,
    warned_fallback: AtomicBool,
    fallback_reason: Mutex<Option<String>>,
}

impl WarmWorkerPool {
    /// Create a new warm worker pool for `server_cmd` with the given `config`.
    pub fn new(server_cmd: WorkerCommand, config: WarmWorkerPoolConfig) -> Self {
        let mut raw_cmd = Vec::with_capacity(1 + server_cmd.args.len());
        raw_cmd.push(server_cmd.program.clone());
        raw_cmd.extend(server_cmd.args.iter().cloned());
        let recorded_command = crate::runner::expand_rewind_argfiles_in_command(&raw_cmd);
        Self {
            server_cmd,
            recorded_command,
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
            retired_workers: AtomicUsize::new(0),
            retire_reasons: Mutex::new(BTreeMap::new()),
            warned_fallback: AtomicBool::new(false),
            fallback_reason: Mutex::new(None),
        }
    }

    /// Returns the first reason warm execution fell back to one-shot workers, if any.
    pub fn fallback_reason(&self) -> Option<String> {
        self.fallback_reason
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn record_fallback_warning(&self, reason: &str) {
        {
            let mut guard = self
                .fallback_reason
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if guard.is_none() {
                *guard = Some(reason.to_string());
            }
        }
        if !self.warned_fallback.swap(true, Ordering::AcqRel) {
            eprintln!(
                "[rewind] warm worker pool unavailable, falling back to one-shot workers: {reason}"
            );
        }
    }

    /// Return a snapshot of execution and verification statistics.
    pub fn stats(&self) -> WarmWorkerStats {
        WarmWorkerStats {
            warm_runs: self.warm_runs.load(Ordering::Relaxed),
            fallback_runs: self.fallback_runs.load(Ordering::Relaxed),
            verified_samples: self.verified_samples.load(Ordering::Relaxed),
            verification_mismatches: self.verification_mismatches.load(Ordering::Relaxed),
            retired_workers: self.retired_workers.load(Ordering::Relaxed),
            retire_reasons: self
                .retire_reasons
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
            fallback_reason: self.fallback_reason(),
        }
    }

    /// Kill and reap a worker that must not run another seed, count it, and leave a
    /// [`WORKER_LIFECYCLE_FILE`] sidecar in `run_dir` (the run after which it was retired).
    fn retire_worker(
        &self,
        mut client: WarmWorkerClient,
        run_dir: &std::path::Path,
        reason: &str,
        surviving_threads: &[String],
    ) {
        client.guard.kill_and_reap();
        drop(client);
        self.release_slot(None);
        self.retired_workers.fetch_add(1, Ordering::Relaxed);
        let code = reason.split(':').next().unwrap_or(reason).trim().to_string();
        *self
            .retire_reasons
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(code)
            .or_insert(0) += 1;
        write_lifecycle_sidecar(run_dir, reason, surviving_threads);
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
            let require_req_id = self.config.require_ping_request_id
                || (!self.config.allow_legacy_handshake
                    && is_jvm_warm_server_command(&self.server_cmd));
            match WarmWorkerClient::spawn_with_handshake(
                &self.server_cmd,
                self.config.wall_timeout_ms,
                self.config.allow_legacy_handshake,
                require_req_id,
            ) {
                Ok(client) => CheckoutOutcome::Client(client),
                Err(err) => {
                    self.record_fallback_warning(&format!("{err:#}"));
                    self.release_slot(None);
                    CheckoutOutcome::Fallback
                }
            }
        } else {
            CheckoutOutcome::Fallback
        }
    }

    fn server_command_vec(&self) -> Vec<String> {
        self.recorded_command.clone()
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
        self.execute_run_with_port_range(store, adapter, req, run_index, None)
    }

    fn requested_python_hash_seed(
        adapter: &dyn WorkerAdapter,
        req: &RunRequest,
        server_cmd: &WorkerCommand,
        client: Option<&WarmWorkerClient>,
    ) -> Option<String> {
        if req.runtime != crate::schema::RuntimeKind::Python {
            return None;
        }
        let binds_hash_seed = worker_cmd_env_value(server_cmd, "PYTHONHASHSEED").is_some()
            || is_python_fork_server_command(server_cmd)
            || client.is_some_and(|c| c.reported_python_hash_seed.is_some());
        if !binds_hash_seed {
            return None;
        }
        if let Ok(Some(req_server_cmd)) = adapter.build_server_command(req) {
            if let Some(seed) = worker_cmd_env_value(&req_server_cmd, "PYTHONHASHSEED") {
                return Some(seed.to_string());
            }
        }
        Some(SplitMix64::python_hash_seed(req.seed).to_string())
    }

    fn warm_launch_fingerprint(&self, adapter: &dyn WorkerAdapter, req: &RunRequest) -> String {
        let base_fp = adapter.launch_fingerprint(req);
        let expanded_server_cmd = WorkerCommand {
            program: self
                .recorded_command
                .first()
                .cloned()
                .unwrap_or_else(|| self.server_cmd.program.clone()),
            args: self
                .recorded_command
                .get(1..)
                .map(|s| s.to_vec())
                .unwrap_or_else(|| self.server_cmd.args.clone()),
            env: self.server_cmd.env.clone(),
            cwd: self.server_cmd.cwd.clone(),
        };
        let server_fp =
            worker_command_fingerprint(&expanded_server_cmd, &[base_fp.as_str(), "warm"]);
        format!("warm:{server_fp}")
    }

    /// Execute a single run via the warm worker pool using an optional pre-allocated [`PortRange`].
    pub fn execute_run_with_port_range(
        &self,
        store: &RunStore,
        adapter: &dyn WorkerAdapter,
        req: &RunRequest,
        run_index: usize,
        allocated_range: Option<PortRange>,
    ) -> Result<SingleRunOutcome> {
        let mut resolved_req = resolve_ambient_execution_overrides(req);
        let adapter_policy = adapter.launch_policy_override();
        apply_adapter_policy_to_request(&mut resolved_req, &adapter_policy);
        let req = &resolved_req;

        if self.is_disabled()
            || adapter_policy.no_warm_pool
            || adapter_policy.netns
            || adapter_policy.empty_home
            || adapter_policy.empty_path
        {
            self.fallback_runs.fetch_add(1, Ordering::Relaxed);
            return execute_single_run_with_options(store, adapter, req, allocated_range, false);
        }

        let effective_port_range = resolve_effective_port_range(req, allocated_range)?;
        let warm_fp = self.warm_launch_fingerprint(adapter, req);
        let (cache_info, cached_hit) = check_warm_result_cache_with_policy(
            store,
            req,
            &warm_fp,
            &adapter_policy,
            effective_port_range,
        )?;
        if let Some(outcome) = cached_hit {
            let run_dir = store.root().join(&outcome.record.run_id);
            if run_dir.is_dir() {
                let _ = persist_effective_launch_policy(
                    &run_dir,
                    req,
                    effective_port_range,
                    &adapter_policy,
                    &self.server_cmd.env,
                );
            }
            return Ok(outcome);
        }

        if let Some(cmd_seed) = worker_cmd_env_value(&self.server_cmd, "PYTHONHASHSEED") {
            let req_seed = Self::requested_python_hash_seed(adapter, req, &self.server_cmd, None);
            if req_seed.as_deref().is_some_and(|s| s != cmd_seed) {
                self.fallback_runs.fetch_add(1, Ordering::Relaxed);
                return execute_single_run_with_options(
                    store,
                    adapter,
                    req,
                    allocated_range,
                    false,
                );
            }
        }

        let mut client = match self.checkout_client() {
            CheckoutOutcome::Client(c) => c,
            CheckoutOutcome::Fallback => {
                self.fallback_runs.fetch_add(1, Ordering::Relaxed);
                return execute_single_run_with_options(
                    store,
                    adapter,
                    req,
                    allocated_range,
                    false,
                );
            }
        };

        let req_seed =
            Self::requested_python_hash_seed(adapter, req, &self.server_cmd, Some(&client));
        if client.mismatches_python_hash_seed(req_seed.as_deref()) {
            self.release_slot(Some(client));
            self.fallback_runs.fetch_add(1, Ordering::Relaxed);
            return execute_single_run_with_options(
                store,
                adapter,
                req,
                allocated_range,
                false,
            );
        }

        let prepared = match prepare_run_with_port_range_and_policy(
            store,
            req,
            effective_port_range,
            &adapter_policy,
        ) {
            Ok(p) => p,
            Err(e) => {
                self.release_slot(Some(client));
                return Err(e);
            }
        };
        if let Err(e) = persist_effective_launch_policy(
            &prepared.abs_run_dir,
            req,
            effective_port_range,
            &adapter_policy,
            &self.server_cmd.env,
        ) {
            self.release_slot(Some(client));
            return Err(e);
        }

        let env = build_worker_env_map_for_config(
            req,
            &prepared.worker_config,
            &self.server_cmd.env,
        );
        let started_at_utc = Utc::now().to_rfc3339();
        let timer = Instant::now();
        let wall_timeout_ms = effective_wall_timeout_ms(self.config.wall_timeout_ms);

        // The worker also writes `.worker_result.json` from endSession, before its teardown. If the
        // process then dies or hangs, that file is the run's result; never let an older one count.
        let result_path = prepared.abs_run_dir.join(".worker_result.json");
        let _ = std::fs::remove_file(&result_path);
        let sent_at = std::time::SystemTime::now();
        // The worker's watchdog fires at the limit and writes its verdict; ours is the backstop after a grace.
        let reply = client.run_reply(
            &prepared.worker_config,
            &env,
            Duration::from_millis(
                wall_timeout_ms.saturating_add(watchdog_kill_grace_ms(wall_timeout_ms)),
            ),
        );
        let reply = match reply {
            Err(err) => {
                client.guard.kill_and_reap();
                match read_completed_worker_result(&result_path, sent_at) {
                    Some(result) => {
                        let reason = match &err {
                            WarmRunError::Timeout(ms) => {
                                format!("teardown_timeout: no response within {ms}ms after the result was written")
                            }
                            WarmRunError::Transport(e) => {
                                format!("worker_lost_after_result: {e}")
                            }
                        };
                        Ok(WarmRunReply {
                            result,
                            lifecycle: WarmRunLifecycle {
                                reusable: false,
                                retire_reason: Some(reason),
                                surviving_threads: Vec::new(),
                            },
                        })
                    }
                    None => Err(err),
                }
            }
            ok => ok,
        };
        // F-FRAME-01: the worker's own watchdog halted it at the wall-clock limit without a result. That is a
        // wall timeout, not a transport failure to retry in a fresh process (which would hang just as long).
        let reply = match reply {
            Err(WarmRunError::Transport(_))
                if is_watchdog_wall_timeout_exit(
                    None,
                    timer.elapsed().as_millis() as u64,
                    wall_timeout_ms,
                ) =>
            {
                Err(WarmRunError::Timeout(wall_timeout_ms))
            }
            other => other,
        };
        let worker_result = match reply {
            Ok(WarmRunReply { result, lifecycle }) if !lifecycle.reusable => {
                let reason = lifecycle
                    .retire_reason
                    .unwrap_or_else(|| "worker_requested_retire".to_string());
                self.retire_worker(
                    client,
                    &prepared.abs_run_dir,
                    &reason,
                    &lifecycle.surviving_threads,
                );
                self.warm_runs.fetch_add(1, Ordering::Relaxed);
                return self.finish_warm_run(
                    store,
                    adapter,
                    req,
                    run_index,
                    allocated_range,
                    cache_info,
                    prepared,
                    started_at_utc,
                    timer.elapsed().as_millis() as u64,
                    result,
                );
            }
            Ok(WarmRunReply { result, .. }) => result,
            Err(WarmRunError::Timeout(timeout_ms)) => {
                drop(client);
                self.release_slot(None);
                self.warm_runs.fetch_add(1, Ordering::Relaxed);
                let duration_ms = timer.elapsed().as_millis() as u64;
                let timeout_result = WorkerResult {
                    status: RunStatus::Timeout,
                    exit_code: 124,
                    steps: 0,
                    virtual_time_ns: 0,
                    event_count: None,
                    event_hash: None,
                    failure: Some(FailureInfo {
                        kind: "wall_timeout".to_string(),
                        message: format!(
                            "warm worker exceeded wall-clock timeout of {timeout_ms}ms"
                        ),
                        step: None,
                        thread: None,
                        location: None,
                        deadlock: None,
                        divergence: None,
                    }),
                    first_concurrent_step: None,
                    last_concurrent_step: None,
                    had_unmanaged: false,
                    had_external_io: false,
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
                    instrumentation_gaps: None,
                };
                return finalize_worker_run(
                    store,
                    req,
                    prepared,
                    self.server_command_vec(),
                    started_at_utc,
                    duration_ms,
                    timeout_result,
                    None,
                );
            }
            Err(WarmRunError::Transport(_)) => {
                drop(client);
                self.release_slot(None);
                let _ = store.delete_run(&prepared.run_id);
                self.fallback_runs.fetch_add(1, Ordering::Relaxed);
                return execute_single_run_with_options(
                    store,
                    adapter,
                    req,
                    allocated_range,
                    false,
                );
            }
        };
        let duration_ms = timer.elapsed().as_millis() as u64;
        self.release_slot(Some(client));
        self.warm_runs.fetch_add(1, Ordering::Relaxed);
        self.finish_warm_run(
            store,
            adapter,
            req,
            run_index,
            allocated_range,
            cache_info,
            prepared,
            started_at_utc,
            duration_ms,
            worker_result,
        )
    }

    /// Finalize a warm run's record, then run sampled / non-pass fresh-process verification.
    #[allow(clippy::too_many_arguments)]
    fn finish_warm_run(
        &self,
        store: &RunStore,
        adapter: &dyn WorkerAdapter,
        req: &RunRequest,
        run_index: usize,
        allocated_range: Option<PortRange>,
        cache_info: Option<(crate::cache::ResultCache, String)>,
        prepared: crate::runner::PreparedRun,
        started_at_utc: String,
        duration_ms: u64,
        worker_result: WorkerResult,
    ) -> Result<SingleRunOutcome> {
        let is_non_pass = self.config.verify_non_pass
            && (worker_result.status != RunStatus::Pass
                || worker_result.failure.is_some()
                || crate::runner::worker_result_pass_contradiction(&worker_result).is_some());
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

        let is_wall_timeout = warm_outcome.record.status == RunStatus::Timeout
            && warm_outcome
                .record
                .failure
                .as_ref()
                .is_some_and(|f| f.kind == "wall_timeout");
        if !should_verify || is_wall_timeout {
            return Ok(warm_outcome);
        }

        let mut verify_req = req.clone();
        verify_req.pass_fast = false;
        verify_req.no_cache = true;
        let fresh_outcome = execute_single_run_with_options(
            store,
            adapter,
            &verify_req,
            allocated_range,
            false,
        )?;

        if crate::evidence::is_replay_equivalent(&warm_outcome.record, &fresh_outcome.record) {
            self.verified_samples.fetch_add(1, Ordering::Relaxed);

            // Admit through the shared admission rule on the sampled fresh cold run's evidence
            // (it parsed its events and wrote a schedule); the warm record must qualify too.
            if let Some((cache, cache_key)) = cache_info {
                if crate::cache::record_is_admissible_pass(&warm_outcome.record).is_ok() {
                    if let Ok((_, fresh_dir)) = store.resolve_run(&fresh_outcome.record.run_id) {
                        if let Ok((fresh_events, _)) =
                            crate::events::read_and_validate_events(&fresh_dir.join("events.jsonl"))
                        {
                            let _ = admit_pass(
                                &cache,
                                cache_key,
                                &PassEvidence {
                                    record: &fresh_outcome.record,
                                    run_dir: &fresh_dir,
                                    events: Some(fresh_events.as_slice()),
                                    worker_had_unmanaged: had_unmanaged_flag,
                                    worker_had_external_io: had_external_io_flag,
                                    instrumentation_complete: !fresh_dir
                                        .join(crate::coverage::INSTRUMENTATION_GAPS_FILENAME)
                                        .is_file(),
                                    fault_specs_empty: req.perturbations.fault_specs.is_empty(),
                                    pass_fast: false,
                                    first_concurrent_step: fresh_outcome.first_concurrent_step,
                                    last_concurrent_step: fresh_outcome.last_concurrent_step,
                                    conflict_sites: &fresh_outcome.conflict_sites,
                                },
                            );
                        }
                    }
                }
            }
            let _ = store.delete_run(&fresh_outcome.record.run_id);
            Ok(warm_outcome)
        } else {
            self.verification_mismatches.fetch_add(1, Ordering::Relaxed);
            self.record_fallback_warning(
                "sampled fresh-process verification mismatch; warm pool disabled",
            );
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
            wall_timeout_ms: DEFAULT_WALL_TIMEOUT_MS,
            forced_step: None,
            forced_tid: None,
            record_branch_points: false,
            port_isolation: false,
            port_range_base: None,
            port_range_size: None,
            netns: false,
            snapshot: crate::snapshot::SnapshotRunConfig::default(),
            no_warm_pool: false,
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

    /// A2:WARM-11: a warm worker leads its own process group (so its in-JVM orphan scan cannot see sibling
    /// workers or the CLI), and kill_and_reap's group kill reaches the worker's descendants.
    #[cfg(unix)]
    #[test]
    fn warm_worker_spawns_in_own_process_group_and_reaps_descendants() {
        let Some(py) = python_bin() else {
            return;
        };
        let dir = tempdir().unwrap();
        let info = dir.path().join("pg.txt");
        let script = r#"
import sys, json, os, subprocess
child = subprocess.Popen(["sleep", "30"])
tmp = sys.argv[1] + ".tmp"
with open(tmp, "w") as f:
    f.write("%d %d %d" % (os.getpid(), os.getpgrp(), child.pid))
os.replace(tmp, sys.argv[1])
for line in sys.stdin:
    msg = json.loads(line.strip())
    if msg["op"] == "ping":
        print(json.dumps({"op": "pong"}), flush=True)
    elif msg["op"] == "shutdown":
        break
"#;
        let cmd = WorkerCommand {
            program: py,
            args: vec![
                "-u".to_string(),
                "-c".to_string(),
                script.to_string(),
                info.to_string_lossy().into_owned(),
            ],
            env: Vec::new(),
            cwd: None,
        };
        let mut client = WarmWorkerClient::spawn_with_timeout(&cmd, 30_000).unwrap();
        let text = fs::read_to_string(&info).unwrap();
        let nums: Vec<i64> = text.split_whitespace().map(|s| s.parse().unwrap()).collect();
        let (pid, pgid, grandchild) = (nums[0], nums[1], nums[2]);
        assert_eq!(pid, pgid, "warm worker must lead its own process group");
        let alive = |p: i64| {
            Command::new("ps")
                .args(["-o", "stat=", "-p", &p.to_string()])
                .output()
                .map(|o| {
                    let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
                    o.status.success() && !s.is_empty() && !s.starts_with('Z')
                })
                .unwrap_or(false)
        };
        assert!(alive(grandchild), "worker's child must be alive before kill_and_reap");
        client.guard.kill_and_reap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while alive(grandchild) && Instant::now() < deadline {
            std::thread::yield_now();
        }
        let still = alive(grandchild);
        if still {
            let _ = Command::new("kill").args(["-9", &grandchild.to_string()]).status();
        }
        assert!(!still, "kill_and_reap must reach the worker's descendants via its process group");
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
        let req = WarmWorkerRequest::Ping { request_id: None };
        assert_eq!(serde_json::to_string(&req).unwrap(), r#"{"op":"ping"}"#);

        let req_with_id = WarmWorkerRequest::Ping {
            request_id: Some("ping-nonce-1".to_string()),
        };
        assert_eq!(
            serde_json::to_string(&req_with_id).unwrap(),
            r#"{"op":"ping","requestId":"ping-nonce-1"}"#
        );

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
            pass_fast: true,
            first_concurrent_step: Some(2),
            last_concurrent_step: Some(8),
            pct_horizon: Some(10),
            conflict_sites: vec!["L1".to_string()],
            forced_step: None,
            forced_tid: None,
            record_branch_points: false,
            turbo_prefix_until_step: None,
            protocol_version: Some(crate::schema::CLI_PROTOCOL_VERSION),
        };
        let run_req_no_id = WarmWorkerRequest::Run {
            request_id: None,
            config: cfg.clone(),
            env: env.clone(),
        };
        let val_no_id = serde_json::to_value(&run_req_no_id).unwrap();
        assert_eq!(val_no_id["op"], "run");
        assert!(val_no_id.get("requestId").is_none());

        let run_req = WarmWorkerRequest::Run {
            request_id: Some("req-abc-1".to_string()),
            config: cfg,
            env,
        };
        let val = serde_json::to_value(&run_req).unwrap();
        assert_eq!(val["op"], "run");
        assert_eq!(val["requestId"], "req-abc-1");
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
                ..WarmWorkerPoolConfig::default()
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
        print(json.dumps({"op": "pong", "ok": True}), flush=True)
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
                ..WarmWorkerPoolConfig::default()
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
        print(json.dumps({"op": "pong"}), flush=True)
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
                    ..WarmWorkerPoolConfig::default()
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
                    ..WarmWorkerPoolConfig::default()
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

    #[test]
    fn warm_worker_receives_watchdog_env_and_kills_hung_worker_on_wall_timeout() {
        let Some(py) = python_bin() else {
            return;
        };
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let env_log = dir.path().join("warm_env.txt");
        let env_log_str = env_log.to_string_lossy().replace('\\', "\\\\");

        let server_script = format!(
            r#"
import sys, json, pathlib, os, time, hashlib
env_log = pathlib.Path("{env_log_str}")
for line in sys.stdin:
    msg = json.loads(line.strip())
    op = msg.get("op")
    if op == "ping":
        tmp_log = env_log.with_suffix(".tmp")
        tmp_log.write_text(
            f"PARENT_PID={{os.environ.get('REWIND_PARENT_PID', '')}}\n"
            f"WALL_TIMEOUT_MS={{os.environ.get('REWIND_WALL_TIMEOUT_MS', '')}}\n"
        )
        os.replace(tmp_log, env_log)
        print(json.dumps({{"op": "pong"}}), flush=True)
    elif op == "run":
        cfg = msg["config"]
        if cfg["seed"] == 1:
            time.sleep(30)
        run_dir = pathlib.Path(cfg["runDir"])
        ev = json.dumps({{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}}, separators=(",", ":")) + "\n"
        h = "sha256:" + hashlib.sha256(ev.encode("utf-8")).hexdigest()
        (run_dir / "events.jsonl").write_text(ev, encoding="utf-8")
        print(json.dumps({{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"eventCount":1,"eventHash":h,"failure":None}}), flush=True)
    elif op == "shutdown":
        break
"#
        );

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
                wall_timeout_ms: 1_000,
                verify_non_pass: true,
                ..WarmWorkerPoolConfig::default()
            },
        );

        let mut req0 = sample_req(0);
        req0.wall_timeout_ms = 1_000;
        req0.no_cache = true;
        let out0 = pool.execute_run(&store, &adapter, &req0, 0).unwrap();
        assert_eq!(out0.record.status, RunStatus::Pass);

        let captured_env = fs::read_to_string(&env_log).unwrap();
        assert!(
            captured_env.contains(&format!("PARENT_PID={}", std::process::id())),
            "env:\n{captured_env}"
        );
        assert!(
            captured_env.contains("WALL_TIMEOUT_MS=1000"),
            "env:\n{captured_env}"
        );

        // Seed 1 hangs for 30s; must be killed quickly and return Timeout(wall_timeout) without fallback.
        let mut req1 = sample_req(1);
        req1.wall_timeout_ms = 1_000;
        req1.no_cache = true;
        let start = Instant::now();
        let out1 = pool.execute_run(&store, &adapter, &req1, 1).unwrap();
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(5),
            "warm wall timeout took too long: {elapsed:?}"
        );
        assert_eq!(out1.record.status, RunStatus::Timeout);
        assert_eq!(out1.record.exit_code, 124);
        assert_eq!(
            out1.record.failure.as_ref().map(|f| f.kind.as_str()),
            Some("wall_timeout")
        );
        assert_eq!(pool.stats().warm_runs, 2);
        assert_eq!(pool.stats().fallback_runs, 0);
    }

    /// Fake warm server. Per seed: `behaviour[seed]` is one of
    /// "ok" (reusable reply), "retire" (reply with reusable=false), "die_after_file" (write a valid
    /// `.worker_result.json` with steps=7, then exit), "hang_after_file" (write it, then sleep),
    /// "die_with_stale_file" (write it with an mtime one hour old, then exit).
    fn lifecycle_server_script(pid_log: &Path, behaviour: &str) -> String {
        let pid_log_str = pid_log.to_string_lossy().replace('\\', "\\\\");
        format!(
            r#"
import sys, json, pathlib, os, hashlib, time
pid_log = pathlib.Path("{pid_log_str}")
behaviour = {behaviour}
for line in sys.stdin:
    msg = json.loads(line.strip())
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
        (run_dir / "events.jsonl").write_text(ev, encoding="utf-8")
        res = {{"status":"pass","exitCode":0,"steps":7,"virtualTimeNs":0,"eventCount":1,"eventHash":h,"failure":None}}
        mode = behaviour.get(str(cfg["seed"]), "ok")
        if mode in ("die_after_file", "hang_after_file", "die_with_stale_file"):
            p = run_dir / ".worker_result.json"
            p.write_text(json.dumps(res), encoding="utf-8")
            if mode == "die_with_stale_file":
                old = time.time() - 3600
                os.utime(p, (old, old))
            if mode == "hang_after_file":
                time.sleep(30)
            sys.exit(3)
        wrapper = {{"op": "result", "ok": True, "result": res}}
        if mode == "retire":
            wrapper["reusable"] = False
            wrapper["retireReason"] = "surviving_threads"
            wrapper["survivingThreads"] = ["stubborn-leak"]
        else:
            wrapper["reusable"] = True
        print(json.dumps(wrapper), flush=True)
    elif op == "shutdown":
        break
"#
        )
    }

    fn lifecycle_pool(py: &str, pid_log: &Path, behaviour: &str, wall_timeout_ms: u64) -> (WarmWorkerPool, MockWarmAdapter) {
        let adapter = MockWarmAdapter {
            python: py.to_string(),
            server_script: lifecycle_server_script(pid_log, behaviour),
            oneshot_script: standard_oneshot_script(),
            enable_server: true,
        };
        let server_cmd = adapter.build_server_command(&sample_req(0)).unwrap().unwrap();
        let pool = WarmWorkerPool::new(
            server_cmd,
            WarmWorkerPoolConfig {
                max_workers: 1,
                verify_sample_interval: None,
                wall_timeout_ms,
                verify_non_pass: true,
                ..WarmWorkerPoolConfig::default()
            },
        );
        (pool, adapter)
    }

    fn read_pids(pid_log: &Path) -> Vec<String> {
        fs::read_to_string(pid_log)
            .unwrap_or_default()
            .lines()
            .map(|s| s.to_string())
            .collect()
    }

    #[test]
    fn warm_worker_pool_retires_worker_that_reports_unfit_for_reuse() {
        let Some(py) = python_bin() else {
            return;
        };
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let pid_log = dir.path().join("pids.log");
        let (pool, adapter) = lifecycle_pool(&py, &pid_log, r#"{"1": "retire"}"#, DEFAULT_WALL_TIMEOUT_MS);

        let mut run_ids = Vec::new();
        for idx in 0..4 {
            let mut req = sample_req(idx as u64);
            req.no_cache = true;
            let out = pool.execute_run(&store, &adapter, &req, idx).unwrap();
            assert_eq!(out.record.status, RunStatus::Pass);
            assert_eq!(out.record.steps, 7, "warm result is used even when the worker retires");
            run_ids.push(out.record.run_id.clone());
        }
        let pids = read_pids(&pid_log);
        assert_eq!(pids.len(), 4);
        assert_eq!(pids[0], pids[1], "seed 0 leaves the worker fit");
        assert_ne!(pids[1], pids[2], "the worker that answered retire must not run the next seed");
        assert_eq!(pids[2], pids[3]);

        let stats = pool.stats();
        assert_eq!(stats.warm_runs, 4);
        assert_eq!(stats.fallback_runs, 0);
        assert_eq!(stats.retired_workers, 1);
        assert_eq!(stats.retire_reasons.get("surviving_threads"), Some(&1));

        let sidecar = dir.path().join("runs").join(&run_ids[1]).join(WORKER_LIFECYCLE_FILE);
        let doc: serde_json::Value = serde_json::from_str(&fs::read_to_string(&sidecar).unwrap()).unwrap();
        assert_eq!(doc["warm"], true);
        assert_eq!(doc["retired"], true);
        assert_eq!(doc["reason"], "surviving_threads");
        assert_eq!(doc["survivingThreads"][0], "stubborn-leak");
        assert!(!dir.path().join("runs").join(&run_ids[0]).join(WORKER_LIFECYCLE_FILE).exists());
    }

    #[test]
    fn warm_worker_lost_after_writing_result_file_yields_that_result() {
        let Some(py) = python_bin() else {
            return;
        };
        // EOF after the result file was written: the file is the result, no fresh re-run.
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let pid_log = dir.path().join("pids.log");
        let (pool, adapter) =
            lifecycle_pool(&py, &pid_log, r#"{"1": "die_after_file"}"#, DEFAULT_WALL_TIMEOUT_MS);
        for idx in 0..3 {
            let mut req = sample_req(idx as u64);
            req.no_cache = true;
            let out = pool.execute_run(&store, &adapter, &req, idx).unwrap();
            assert_eq!(out.record.status, RunStatus::Pass, "seed {idx}");
            assert_eq!(out.record.steps, 7, "seed {idx}: recovered warm result, not the fresh one-shot (steps=1)");
            if idx == 1 {
                let sidecar = dir.path().join("runs").join(&out.record.run_id).join(WORKER_LIFECYCLE_FILE);
                let doc: serde_json::Value =
                    serde_json::from_str(&fs::read_to_string(&sidecar).unwrap()).unwrap();
                assert!(doc["reason"].as_str().unwrap().starts_with("worker_lost_after_result"), "{doc}");
            }
        }
        let stats = pool.stats();
        assert_eq!(stats.fallback_runs, 0);
        assert_eq!(stats.warm_runs, 3);
        assert_eq!(stats.retired_workers, 1);
        assert_eq!(stats.retire_reasons.get("worker_lost_after_result"), Some(&1));
        let pids = read_pids(&pid_log);
        assert_ne!(pids[1], pids[2]);

        // Hang after the result file: the file wins over a synthetic wall_timeout.
        let dir2 = tempdir().unwrap();
        let store2 = RunStore::new(dir2.path().join("runs"));
        let pid_log2 = dir2.path().join("pids.log");
        let (pool2, adapter2) = lifecycle_pool(&py, &pid_log2, r#"{"0": "hang_after_file"}"#, 400);
        let mut req = sample_req(0);
        req.no_cache = true;
        req.wall_timeout_ms = 400;
        let start = Instant::now();
        let out = pool2.execute_run(&store2, &adapter2, &req, 0).unwrap();
        assert!(start.elapsed() < Duration::from_secs(10));
        assert_eq!(out.record.status, RunStatus::Pass);
        assert_eq!(out.record.steps, 7);
        assert!(out.record.failure.is_none(), "not wall_timeout: {:?}", out.record.failure);
        let stats2 = pool2.stats();
        assert_eq!(stats2.retired_workers, 1);
        assert_eq!(stats2.retire_reasons.get("teardown_timeout"), Some(&1));
        assert_eq!(stats2.fallback_runs, 0);
    }

    #[test]
    fn warm_worker_ignores_stale_result_file_and_falls_back() {
        let Some(py) = python_bin() else {
            return;
        };
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let pid_log = dir.path().join("pids.log");
        let (pool, adapter) =
            lifecycle_pool(&py, &pid_log, r#"{"0": "die_with_stale_file"}"#, DEFAULT_WALL_TIMEOUT_MS);
        let mut req = sample_req(0);
        req.no_cache = true;
        let out = pool.execute_run(&store, &adapter, &req, 0).unwrap();
        assert_eq!(out.record.status, RunStatus::Pass);
        assert_eq!(out.record.steps, 1, "stale file ignored; fresh one-shot result used");
        let stats = pool.stats();
        assert_eq!(stats.fallback_runs, 1);
        assert_eq!(stats.retired_workers, 0);
        assert_eq!(store.list_runs(None, None, 20).unwrap().len(), 1);
    }

    #[test]
    fn warm_run_lifecycle_parses_reusable_and_retire_fields() {
        let res = serde_json::json!({"status": "pass", "survivingThreads": ["a"]});
        let w = serde_json::json!({"op": "result", "result": res});
        let l = WarmRunLifecycle::from_rpc(&w, &res);
        assert!(l.reusable, "absent fields mean reusable (older agents)");
        assert_eq!(l.surviving_threads, vec!["a".to_string()]);
        let w = serde_json::json!({"op": "result", "retireReason": "scheduler_abort:deadlock"});
        let l = WarmRunLifecycle::from_rpc(&w, &res);
        assert!(!l.reusable);
        assert_eq!(l.retire_reason.as_deref(), Some("scheduler_abort:deadlock"));
    }

    #[test]
    fn warm_worker_skips_jvm_stdout_noise_during_handshake_and_runs() {
        let Some(py) = python_bin() else {
            return;
        };
        let dir = tempdir().unwrap();
        let pid_log = dir.path().join("noise_pids.log");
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
        print("[0.012s][info][gc] Using G1", flush=True)
        print("Started recording 1. No limit specified.", flush=True)
        print("WARNING: A Java agent has been loaded dynamically", flush=True)
        print('{{"unrelated":"json"}}', flush=True)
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
        print("[0.045s][info][gc] Pause Young (Normal)", flush=True)
        print("Started recording 2.", flush=True)
        print(f"user stdout for seed {{cfg['seed']}}", flush=True)
        print('{{"userLog":"hello","count":42}}', flush=True)
        res = {{
            "status": "pass",
            "exitCode": 0,
            "steps": 1,
            "virtualTimeNs": 0,
            "eventCount": 1,
            "eventHash": h,
            "failure": None,
        }}
        print(json.dumps({{"op": "result", "ok": True, "result": res}}), flush=True)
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
                ..WarmWorkerPoolConfig::default()
            },
        );

        for idx in 0..4 {
            let mut req = sample_req(idx as u64);
            req.pass_fast = idx > 0;
            req.no_cache = true;
            let outcome = pool.execute_run(&store, &adapter, &req, idx).unwrap();
            assert_eq!(outcome.record.status, RunStatus::Pass);
            assert_eq!(outcome.record.event_count, 1);
            assert!(!outcome.cache_hit);
        }

        let stats = pool.stats();
        assert_eq!(stats.warm_runs, 4);
        assert_eq!(stats.fallback_runs, 0);
        assert!(stats.fallback_reason.is_none());
        assert!(pool.fallback_reason().is_none());

        let pids = read_pids(&pid_log);
        assert_eq!(pids.len(), 4);
        assert!(
            pids.windows(2).all(|w| w[0] == w[1]),
            "expected all 4 seeds to reuse one server PID, got {pids:?}"
        );
    }

    #[test]
    fn warm_worker_pool_records_fallback_reason_when_spawn_fails() {
        let Some(py) = python_bin() else {
            return;
        };
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        // Case 1: server prints only JVM stdout noise and exits EOF without replying pong
        let noisy_eof_server = r#"
import sys, json
for line in sys.stdin:
    msg = json.loads(line.strip())
    if msg.get("op") == "ping":
        print("[0.012s][info][gc] Using G1", flush=True)
        print("Started recording 1.", flush=True)
        sys.exit(0)
"#
        .to_string();
        let adapter = MockWarmAdapter {
            python: py,
            server_script: noisy_eof_server,
            oneshot_script: standard_oneshot_script(),
            enable_server: true,
        };
        let server_cmd = adapter.build_server_command(&sample_req(0)).unwrap().unwrap();
        let pool = WarmWorkerPool::new(server_cmd, WarmWorkerPoolConfig::default());
        let mut req0 = sample_req(0);
        req0.no_cache = true;
        let out0 = pool.execute_run(&store, &adapter, &req0, 0).unwrap();
        assert_eq!(out0.record.status, RunStatus::Pass);
        let stats0 = pool.stats();
        assert_eq!(stats0.fallback_runs, 1);
        assert_eq!(stats0.warm_runs, 0);
        assert!(pool.fallback_reason().is_some());
        assert_eq!(stats0.fallback_reason, pool.fallback_reason());
        assert!(
            stats0
                .fallback_reason
                .as_deref()
                .is_some_and(|r| r.contains("Using G1")),
            "expected skipped stdout sample in fallback_reason, got {:?}",
            stats0.fallback_reason
        );

        // Case 2: nonexistent server binary records spawn error in fallback_reason
        let broken_cmd = WorkerCommand {
            program: "/nonexistent/rewind-warm-server-binary".to_string(),
            args: Vec::new(),
            env: Vec::new(),
            cwd: None,
        };
        let broken_pool = WarmWorkerPool::new(broken_cmd, WarmWorkerPoolConfig::default());
        let mut req1 = sample_req(1);
        req1.no_cache = true;
        let out1 = broken_pool.execute_run(&store, &adapter, &req1, 0).unwrap();
        assert_eq!(out1.record.status, RunStatus::Pass);
        let stats1 = broken_pool.stats();
        assert_eq!(stats1.fallback_runs, 1);
        assert!(broken_pool.fallback_reason().is_some());
        assert_eq!(stats1.fallback_reason, broken_pool.fallback_reason());
    }

    #[test]
    fn warm_worker_protocol_frame_helpers_and_error_frames() {
        assert!(!is_valid_ping_json(&serde_json::json!({"ok": true})));
        assert!(!is_valid_ping_json(&serde_json::json!({"op": "READY"})));
        assert!(!is_valid_ping_json(&serde_json::json!({"status": "ok"})));
        assert!(is_valid_ping_json(&serde_json::json!({"op": "pong"})));
        assert!(is_valid_ping_json(&serde_json::json!({"type": "pong", "ok": true})));
        assert!(!is_valid_ping_json(&serde_json::json!({"op": "pong", "ok": false})));
        assert!(!is_valid_ping_json(&serde_json::json!({"unrelated": "json"})));

        assert!(is_valid_ping_json_with_legacy(&serde_json::json!({"ok": true}), true));
        assert!(is_valid_ping_json_with_legacy(&serde_json::json!({"op": "READY"}), true));
        assert!(is_valid_ping_json_with_legacy(&serde_json::json!({"status": "ok"}), true));
        assert!(!is_valid_ping_json_with_legacy(&serde_json::json!({"ok": false}), true));

        assert!(is_protocol_error_json(&serde_json::json!({"op": "error", "message": "bad"})));
        assert!(is_protocol_error_json(&serde_json::json!({"ok": false})));
        assert!(!is_protocol_error_json(&serde_json::json!({"unrelated": "json"})));

        let Some(py) = python_bin() else {
            return;
        };
        let dir = tempdir().unwrap();
        let error_server = r#"
import sys, json
for line in sys.stdin:
    msg = json.loads(line.strip())
    if msg.get("op") == "ping":
        print(json.dumps({"op": "pong"}), flush=True)
    elif msg.get("op") == "run":
        print(json.dumps({"op": "error", "message": "boom"}), flush=True)
    elif msg.get("op") == "shutdown":
        break
"#;
        let cmd = WorkerCommand {
            program: py,
            args: vec!["-u".to_string(), "-c".to_string(), error_server.to_string()],
            env: Vec::new(),
            cwd: None,
        };
        let mut client = WarmWorkerClient::spawn_with_timeout(&cmd, 5_000).unwrap();
        let cfg = WorkerConfig {
            run_id: "r_err".to_string(),
            run_dir: dir.path().to_string_lossy().into_owned(),
            mode: "run".to_string(),
            strategy: StrategyKind::Pct,
            seed: 0,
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
            protocol_version: Some(crate::schema::CLI_PROTOCOL_VERSION),
        };
        let err = client
            .run_reply(&cfg, &BTreeMap::new(), Duration::from_secs(5))
            .unwrap_err();
        assert!(
            matches!(err, WarmRunError::Transport(_)),
            "expected Transport error for error frame, got {err:?}"
        );
    }

    #[test]
    fn warm_worker_request_id_ignores_spoofed_frames_and_rejects_bare_result() {
        let Some(py) = python_bin() else {
            return;
        };
        let dir = tempdir().unwrap();

        let make_cfg = |run_id: &str, seed: u64| WorkerConfig {
            run_id: run_id.to_string(),
            run_dir: dir.path().join(run_id).to_string_lossy().into_owned(),
            mode: "run".to_string(),
            strategy: StrategyKind::Pct,
            seed,
            depth: 3,
            max_steps: 100,
            timeout_virtual_ns: 1000,
            fork_from_step: None,
            parent_schedule_path: None,
            parent_events_path: None,
            target: "t".to_string(),
            target_kind: "main".to_string(),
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
            protocol_version: Some(crate::schema::CLI_PROTOCOL_VERSION),
        };

        // 1. Server advertising agentProtocolVersion=2 + supportsRequestId=true:
        //    - Spoofed result frames (missing requestId or mismatched requestId) and spoofed error frames are skipped.
        //    - Real result with matching requestId wins.
        //    - Bare unwrapped WorkerResult is rejected immediately as Transport error.
        let v2_server = r#"
import sys, json
seen_ids = []
for line in sys.stdin:
    msg = json.loads(line.strip())
    op = msg.get("op")
    if op == "ping":
        print(json.dumps({"op": "pong", "ok": True, "agentProtocolVersion": 2, "supportsRequestId": True}), flush=True)
    elif op == "run":
        rid = msg.get("requestId")
        assert isinstance(rid, str) and len(rid) >= 32, f"missing/short requestId: {rid!r}"
        seen_ids.append(rid)
        assert len(seen_ids) == len(set(seen_ids)), f"duplicate requestId: {seen_ids}"
        seed = msg["config"]["seed"]
        if seed == 1:
            spoof_pass = {"status":"pass","exitCode":0,"steps":999,"virtualTimeNs":0,"failure":None}
            real_fail = {"status":"fail","exitCode":1,"steps":42,"virtualTimeNs":0,"failure":None}
            # Missing requestId
            print(json.dumps({"op": "result", "ok": True, "result": spoof_pass}), flush=True)
            # Wrong requestId
            print(json.dumps({"op": "result", "ok": True, "requestId": "spoofed-wrong-id", "result": spoof_pass}), flush=True)
            # Spoofed error frame without matching requestId
            print(json.dumps({"op": "error", "error": "spoofed error"}), flush=True)
            print(json.dumps({"op": "result", "ok": False, "error": "spoofed result err"}), flush=True)
            # Real response with matching requestId
            print(json.dumps({"op": "result", "ok": True, "requestId": rid, "result": real_fail, "reusable": True}), flush=True)
        elif seed == 2:
            # Bare unwrapped WorkerResult must be rejected when supportsRequestId=true
            print(json.dumps({"status":"pass","exitCode":0,"steps":77,"virtualTimeNs":0,"failure":None}), flush=True)
        elif seed == 3:
            # Matching requestId error frame must still surface as Transport error
            print(json.dumps({"op": "result", "ok": False, "requestId": rid, "error": "real rpc error"}), flush=True)
    elif op == "shutdown":
        break
"#;
        let cmd_v2 = WorkerCommand {
            program: py.clone(),
            args: vec!["-u".to_string(), "-c".to_string(), v2_server.to_string()],
            env: Vec::new(),
            cwd: None,
        };
        let mut client = WarmWorkerClient::spawn_with_timeout(&cmd_v2, 5_000).unwrap();
        assert!(client.supports_request_id());

        let reply1 = client
            .run_reply(&make_cfg("r_spoof", 1), &BTreeMap::new(), Duration::from_secs(5))
            .unwrap();
        assert_eq!(reply1.result.status, RunStatus::Fail);
        assert_eq!(reply1.result.steps, 42);

        let err_bare = client
            .run_reply(&make_cfg("r_bare", 2), &BTreeMap::new(), Duration::from_secs(5))
            .unwrap_err();
        assert!(
            matches!(err_bare, WarmRunError::Transport(_)),
            "expected Transport error when v2 worker returns bare WorkerResult, got {err_bare:?}"
        );

        let mut client_err = WarmWorkerClient::spawn_with_timeout(&cmd_v2, 5_000).unwrap();
        let err_real = client_err
            .run_reply(&make_cfg("r_err2", 3), &BTreeMap::new(), Duration::from_secs(5))
            .unwrap_err();
        assert!(
            matches!(err_real, WarmRunError::Transport(_)),
            "expected Transport error when v2 worker returns matching requestId error frame, got {err_real:?}"
        );

        // 2. agentProtocolVersion=2 alone (without explicit supportsRequestId) also enables requestId enforcement.
        let v2_ver_only = r#"
import sys, json
for line in sys.stdin:
    msg = json.loads(line.strip())
    if msg.get("op") == "ping":
        print(json.dumps({"op": "pong", "ok": True, "agentProtocolVersion": 2}), flush=True)
    elif msg.get("op") == "run":
        print(json.dumps({"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":None}), flush=True)
    elif msg.get("op") == "shutdown":
        break
"#;
        let cmd_v2_only = WorkerCommand {
            program: py.clone(),
            args: vec!["-u".to_string(), "-c".to_string(), v2_ver_only.to_string()],
            env: Vec::new(),
            cwd: None,
        };
        let mut client_v2_only = WarmWorkerClient::spawn_with_timeout(&cmd_v2_only, 5_000).unwrap();
        assert!(client_v2_only.supports_request_id());
        let err_v2_only = client_v2_only
            .run_reply(&make_cfg("r_v2_only", 1), &BTreeMap::new(), Duration::from_secs(5))
            .unwrap_err();
        assert!(matches!(err_v2_only, WarmRunError::Transport(_)));

        // 3. Legacy v1 worker (agentProtocolVersion=1 / no supportsRequestId) keeps backward compatibility.
        let v1_server = r#"
import sys, json
for line in sys.stdin:
    msg = json.loads(line.strip())
    if msg.get("op") == "ping":
        print(json.dumps({"op": "pong", "ok": True, "agentProtocolVersion": 1}), flush=True)
    elif msg.get("op") == "run":
        if msg["config"]["seed"] == 1:
            print(json.dumps({"status":"pass","exitCode":0,"steps":11,"virtualTimeNs":0,"failure":None}), flush=True)
        else:
            print(json.dumps({"op": "result", "ok": True, "result": {"status":"pass","exitCode":0,"steps":12,"virtualTimeNs":0,"failure":None}}), flush=True)
    elif msg.get("op") == "shutdown":
        break
"#;
        let cmd_v1 = WorkerCommand {
            program: py,
            args: vec!["-u".to_string(), "-c".to_string(), v1_server.to_string()],
            env: Vec::new(),
            cwd: None,
        };
        let mut client_v1 = WarmWorkerClient::spawn_with_timeout(&cmd_v1, 5_000).unwrap();
        assert!(!client_v1.supports_request_id());
        assert_eq!(
            client_v1
                .run_reply(&make_cfg("r_v1_bare", 1), &BTreeMap::new(), Duration::from_secs(5))
                .unwrap()
                .result
                .steps,
            11
        );
        assert_eq!(
            client_v1
                .run_reply(&make_cfg("r_v1_wrap", 2), &BTreeMap::new(), Duration::from_secs(5))
                .unwrap()
                .result
                .steps,
            12
        );
    }

    #[test]
    fn warm_worker_ping_correlates_nonce_and_rejects_unsolicited_ok_true_and_ready() {
        let Some(py) = python_bin() else {
            return;
        };
        let dir = tempdir().unwrap();

        let make_cfg = |run_id: &str| WorkerConfig {
            run_id: run_id.to_string(),
            run_dir: dir.path().join(run_id).to_string_lossy().into_owned(),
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
            target_kind: "main".to_string(),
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
            protocol_version: Some(crate::schema::CLI_PROTOCOL_VERSION),
        };

        // 1. Default strict mode skips stray {"ok":true}, {"status":"ok"}, {"op":"ready"}, bare "ready"/"pong",
        //    mismatched requestId pong, and mismatched requestId error frames before accepting the real pong.
        let noisy_v2_server = r#"
import sys, json
for line in sys.stdin:
    msg = json.loads(line.strip())
    op = msg.get("op")
    if op == "ping":
        pid = msg.get("requestId")
        assert isinstance(pid, str) and len(pid) >= 32, f"missing ping requestId: {pid!r}"
        print(json.dumps({"ok": True}), flush=True)
        print(json.dumps({"status": "ok"}), flush=True)
        print(json.dumps({"op": "ready"}), flush=True)
        print("ready", flush=True)
        print("pong", flush=True)
        print(json.dumps({"op": "pong", "ok": True, "requestId": "wrong-ping-nonce"}), flush=True)
        print(json.dumps({"op": "error", "requestId": "wrong-ping-nonce", "error": "spoofed"}), flush=True)
        print(json.dumps({
            "op": "pong",
            "ok": True,
            "agentProtocolVersion": 2,
            "supportsRequestId": True,
            "requestId": pid,
        }), flush=True)
    elif op == "run":
        rid = msg.get("requestId")
        print(json.dumps({"op": "result", "ok": True, "result": {"status":"pass","exitCode":0,"steps":99,"virtualTimeNs":0,"failure":None}}), flush=True)
        print(json.dumps({"op": "result", "ok": True, "requestId": rid, "result": {"status":"fail","exitCode":1,"steps":7,"virtualTimeNs":0,"failure":None}}), flush=True)
    elif op == "shutdown":
        break
"#;
        let cmd = WorkerCommand {
            program: py.clone(),
            args: vec!["-u".to_string(), "-c".to_string(), noisy_v2_server.to_string()],
            env: Vec::new(),
            cwd: None,
        };
        let mut client = WarmWorkerClient::spawn_with_timeout(&cmd, 5_000).unwrap();
        assert!(
            client.supports_request_id(),
            "stray startup stdout must not downgrade supports_request_id"
        );
        let reply = client
            .run_reply(&make_cfg("r_nonce"), &BTreeMap::new(), Duration::from_secs(5))
            .unwrap();
        assert_eq!(reply.result.status, RunStatus::Fail);
        assert_eq!(reply.result.steps, 7);

        // 2. When require_ping_request_id=true, even stray {"op":"pong","ok":true} without requestId is ignored.
        let stray_pong_no_id = r#"
import sys, json
for line in sys.stdin:
    msg = json.loads(line.strip())
    if msg.get("op") == "ping":
        pid = msg.get("requestId")
        print(json.dumps({"op": "pong", "ok": True}), flush=True)
        print(json.dumps({
            "op": "pong",
            "ok": True,
            "agentProtocolVersion": 2,
            "supportsRequestId": True,
            "requestId": pid,
        }), flush=True)
    elif msg.get("op") == "shutdown":
        break
"#;
        let cmd_strict_nonce = WorkerCommand {
            program: py.clone(),
            args: vec!["-u".to_string(), "-c".to_string(), stray_pong_no_id.to_string()],
            env: Vec::new(),
            cwd: None,
        };
        let strict_client =
            WarmWorkerClient::spawn_with_handshake(&cmd_strict_nonce, 5_000, false, true).unwrap();
        assert!(strict_client.supports_request_id());

        // 3. Explicit legacy handshake mode accepts "ready" and {"ok":true}.
        let legacy_server = r#"
import sys, json
for line in sys.stdin:
    msg = json.loads(line.strip())
    if msg.get("op") == "ping":
        print("ready", flush=True)
    elif msg.get("op") == "shutdown":
        break
"#;
        let cmd_legacy = WorkerCommand {
            program: py.clone(),
            args: vec!["-u".to_string(), "-c".to_string(), legacy_server.to_string()],
            env: Vec::new(),
            cwd: None,
        };
        assert!(
            WarmWorkerClient::spawn_with_timeout(&cmd_legacy, 400).is_err(),
            "bare 'ready' must be rejected when legacy mode is not configured"
        );
        let legacy_client =
            WarmWorkerClient::spawn_with_handshake(&cmd_legacy, 5_000, true, false).unwrap();
        assert!(!legacy_client.supports_request_id());

        // 4. Bare {"ok":true} alone fails handshake in strict mode.
        let ok_only_server = r#"
import sys, json
for line in sys.stdin:
    msg = json.loads(line.strip())
    if msg.get("op") == "ping":
        print(json.dumps({"ok": True}), flush=True)
        break
"#;
        let cmd_ok_only = WorkerCommand {
            program: py.clone(),
            args: vec!["-u".to_string(), "-c".to_string(), ok_only_server.to_string()],
            env: Vec::new(),
            cwd: None,
        };
        assert!(WarmWorkerClient::spawn_with_timeout(&cmd_ok_only, 2_000).is_err());

        // 5. Python fork_server.py style {"ok":true,"type":"pong"} is accepted in strict mode,
        //    and is_jvm_warm_server_command recognizes RewindRunner --server.
        let py_type_pong_server = r#"
import sys, json
for line in sys.stdin:
    msg = json.loads(line.strip())
    if msg.get("op") == "ping":
        print(json.dumps({"ok": True, "type": "pong"}), flush=True)
    elif msg.get("op") == "shutdown":
        break
"#;
        let cmd_py_pong = WorkerCommand {
            program: py,
            args: vec!["-u".to_string(), "-c".to_string(), py_type_pong_server.to_string()],
            env: Vec::new(),
            cwd: None,
        };
        let client_py = WarmWorkerClient::spawn_with_timeout(&cmd_py_pong, 2_000).unwrap();
        assert!(!client_py.supports_request_id());

        let jvm_cmd = WorkerCommand {
            program: "java".to_string(),
            args: vec![
                "-cp".to_string(),
                "app.jar".to_string(),
                "dev.rewind.agent.RewindRunner".to_string(),
                "--server".to_string(),
            ],
            env: Vec::new(),
            cwd: None,
        };
        assert!(is_jvm_warm_server_command(&jvm_cmd));
        let py_cmd = WorkerCommand {
            program: "python3".to_string(),
            args: vec!["fork_server.py".to_string()],
            env: Vec::new(),
            cwd: None,
        };
        assert!(!is_jvm_warm_server_command(&py_cmd));
    }

    #[test]
    fn warm_worker_run_and_shutdown_do_not_block_on_full_unconsumed_stdin_pipe() {
        let Some(py) = python_bin() else {
            return;
        };
        let dir = tempdir().unwrap();

        // After ping, worker stops draining stdin and sleeps so a large (> pipe buffer) Run write
        // would block indefinitely in stdin.write_all() without a non-blocking/writer-thread deadline.
        let deaf_server = r#"
import sys, json, time
line = sys.stdin.readline()
msg = json.loads(line.strip())
if msg.get("op") == "ping":
    print(json.dumps({
        "op": "pong",
        "ok": True,
        "agentProtocolVersion": 2,
        "supportsRequestId": True,
        "requestId": msg.get("requestId"),
    }), flush=True)
time.sleep(30)
"#;
        let cmd = WorkerCommand {
            program: py,
            args: vec!["-u".to_string(), "-c".to_string(), deaf_server.to_string()],
            env: Vec::new(),
            cwd: None,
        };
        let mut client = WarmWorkerClient::spawn_with_timeout(&cmd, 5_000).unwrap();

        let cfg = WorkerConfig {
            run_id: "r_pipe_full".to_string(),
            run_dir: dir.path().join("r_pipe_full").to_string_lossy().into_owned(),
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
            target_kind: "main".to_string(),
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
            protocol_version: Some(crate::schema::CLI_PROTOCOL_VERSION),
        };
        let mut big_env = BTreeMap::new();
        big_env.insert("BIG_PAYLOAD".to_string(), "x".repeat(512 * 1024));

        let start = Instant::now();
        let err = client
            .run_reply(&cfg, &big_env, Duration::from_millis(250))
            .unwrap_err();
        let elapsed = start.elapsed();
        assert!(
            matches!(err, WarmRunError::Timeout(_)),
            "expected Timeout when request write stalls on full stdin pipe, got {err:?}"
        );
        assert!(
            elapsed < Duration::from_secs(4),
            "bounded request write deadline took too long: {elapsed:?}"
        );

        let shutdown_start = Instant::now();
        client.shutdown();
        assert!(
            shutdown_start.elapsed() < Duration::from_secs(4),
            "shutdown must not block indefinitely"
        );
    }

    #[test]
    fn warm_worker_bounds_stdout_lines_and_fails_oversized_protocol_frames() {
        // 1. Direct bounded frame reader tests (small cap = 32 bytes)
        let input = format!(
            "\n   \r\nhello world\n{}\n  {{bad-protocol-frame:{}\n{{\"ok\":true}}\n",
            "noise_".repeat(12),
            "x".repeat(64),
        );
        let mut reader = BufReader::with_capacity(7, input.as_bytes());
        assert_eq!(
            read_bounded_stdout_frame(&mut reader, 32).unwrap(),
            StdoutFrame::Line("hello world".to_string())
        );
        match read_bounded_stdout_frame(&mut reader, 32).unwrap() {
            StdoutFrame::OversizedNoise { byte_len, preview } => {
                assert_eq!(byte_len, 72);
                assert!(preview.starts_with("noise_"));
            }
            other => panic!("expected OversizedNoise, got {other:?}"),
        }
        match read_bounded_stdout_frame(&mut reader, 32).unwrap() {
            StdoutFrame::OversizedProtocol { byte_len, preview } => {
                assert!(byte_len > 32);
                assert!(preview.starts_with("{bad-protocol-frame:"));
            }
            other => panic!("expected OversizedProtocol, got {other:?}"),
        }
        assert_eq!(
            read_bounded_stdout_frame(&mut reader, 32).unwrap(),
            StdoutFrame::Line("{\"ok\":true}".to_string())
        );
        assert_eq!(
            read_bounded_stdout_frame(&mut reader, 32).unwrap(),
            StdoutFrame::Eof
        );

        // Oversized JSON-like frame hitting EOF without trailing newline still yields OversizedProtocol
        let eof_json = format!("   {{{}", "z".repeat(48));
        let mut eof_reader = BufReader::new(eof_json.as_bytes());
        assert!(matches!(
            read_bounded_stdout_frame(&mut eof_reader, 32).unwrap(),
            StdoutFrame::OversizedProtocol { .. }
        ));

        // Skipped noise samples are bounded in length (with valid UTF-8 boundary handling)
        let mut samples = Vec::new();
        let big_utf8 = "é".repeat(300);
        push_skipped_noise(&mut samples, &big_utf8);
        assert_eq!(samples.len(), 1);
        assert!(samples[0].len() <= MAX_SKIPPED_NOISE_SAMPLE_BYTES + 3);
        assert!(samples[0].ends_with("..."));

        // 2. Live process test: >4 MiB non-JSON noise is drained without retaining, >4 MiB '{...' fails Transport,
        //    and bounded sync_channel shuts down rapidly even under stdout flooding.
        let Some(py) = python_bin() else {
            return;
        };
        let dir = tempdir().unwrap();
        let make_cfg = |run_id: &str, seed: u64| WorkerConfig {
            run_id: run_id.to_string(),
            run_dir: dir.path().join(run_id).to_string_lossy().into_owned(),
            mode: "run".to_string(),
            strategy: StrategyKind::Pct,
            seed,
            depth: 3,
            max_steps: 100,
            timeout_virtual_ns: 1000,
            fork_from_step: None,
            parent_schedule_path: None,
            parent_events_path: None,
            target: "t".to_string(),
            target_kind: "main".to_string(),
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
            protocol_version: Some(crate::schema::CLI_PROTOCOL_VERSION),
        };

        let server_script = r#"
import sys, json
BIG = 4 * 1024 * 1024 + 8192
for line in sys.stdin:
    msg = json.loads(line.strip())
    op = msg.get("op")
    if op == "ping":
        print(json.dumps({
            "op": "pong",
            "ok": True,
            "agentProtocolVersion": 2,
            "supportsRequestId": True,
            "requestId": msg.get("requestId"),
        }), flush=True)
    elif op == "run":
        rid = msg.get("requestId")
        seed = msg["config"]["seed"]
        if seed == 1:
            # 1) >4 MiB non-JSON noise drained before valid result
            sys.stdout.write("NOISE:" + ("n" * BIG) + "\n")
            sys.stdout.flush()
            print(json.dumps({
                "op": "result",
                "ok": True,
                "requestId": rid,
                "reusable": True,
                "result": {"status": "pass", "exitCode": 0, "steps": 19, "virtualTimeNs": 0, "failure": None},
            }), flush=True)
        elif seed == 2:
            # 2) >4 MiB malformed protocol frame must fail with Transport error
            sys.stdout.write('{"op":"result","corrupt":"' + ("a" * BIG) + "\n")
            sys.stdout.flush()
        elif seed == 3:
            # 3) Flood more lines than STDOUT_CHANNEL_CAPACITY without consumer draining
            for i in range(256):
                sys.stdout.write(f"flood-{i}\n")
            sys.stdout.flush()
    elif op == "shutdown":
        break
"#;
        let cmd = WorkerCommand {
            program: py,
            args: vec!["-u".to_string(), "-c".to_string(), server_script.to_string()],
            env: Vec::new(),
            cwd: None,
        };
        let mut client = WarmWorkerClient::spawn_with_timeout(&cmd, 10_000).unwrap();
        let reply = client
            .run_reply(&make_cfg("r_noise", 1), &BTreeMap::new(), Duration::from_secs(10))
            .unwrap();
        assert_eq!(reply.result.status, RunStatus::Pass);
        assert_eq!(reply.result.steps, 19);

        let err = client
            .run_reply(&make_cfg("r_bad_proto", 2), &BTreeMap::new(), Duration::from_secs(10))
            .unwrap_err();
        assert!(
            matches!(err, WarmRunError::Transport(_)),
            "expected Transport error for oversized malformed protocol frame, got {err:?}"
        );
        assert!(
            err.to_string().contains("oversized malformed protocol frame"),
            "unexpected error message: {err}"
        );

        // Verify bounded channel shutdown doesn't block when stdout floods
        let mut flood_client = WarmWorkerClient::spawn_with_timeout(&cmd, 5_000).unwrap();
        let flood_err = flood_client
            .run_reply(&make_cfg("r_flood", 3), &BTreeMap::new(), Duration::from_millis(250))
            .unwrap_err();
        assert!(matches!(flood_err, WarmRunError::Timeout(_)));
        let t_drop = Instant::now();
        flood_client.shutdown();
        assert!(
            t_drop.elapsed() < Duration::from_secs(4),
            "bounded sync_channel shutdown stalled: {:?}",
            t_drop.elapsed()
        );
    }

    #[test]
    fn warm_worker_verification_rejects_empty_trace_unmanaged_and_mismatched_failure() {
        let Some(py) = python_bin() else {
            return;
        };

        // 1. Both warm server and oneshot return empty-trace hash compute_event_hash(b"") ->
        // must NOT count as verified_sample; must treat as verification mismatch and disable pool!
        {
            let dir = tempdir().unwrap();
            let store = RunStore::new(dir.path().join("runs"));
            let empty_hash = compute_event_hash(b"");
            let empty_server = format!(
                r#"
import sys, json
for line in sys.stdin:
    msg = json.loads(line.strip())
    if msg["op"] == "ping":
        print(json.dumps({{"op": "pong"}}), flush=True)
    elif msg["op"] == "run":
        print(json.dumps({{"status":"pass","exitCode":0,"steps":0,"virtualTimeNs":0,"eventCount":0,"eventHash":"{empty_hash}","failure":None}}), flush=True)
    elif msg["op"] == "shutdown":
        break
"#
            );
            let empty_oneshot = r#"
import json, os, pathlib
cfg = json.loads(pathlib.Path(os.environ["REWIND_CONFIG"]).read_text())
run_dir = pathlib.Path(cfg["runDir"])
(run_dir / ".worker_result.json").write_text(json.dumps({
    "status": "pass",
    "exitCode": 0,
    "steps": 0,
    "virtualTimeNs": 0,
    "failure": None,
}), encoding="utf-8")
"#
            .to_string();

            let adapter = MockWarmAdapter {
                python: py.clone(),
                server_script: empty_server,
                oneshot_script: empty_oneshot,
                enable_server: true,
            };
            let server_cmd = adapter.build_server_command(&sample_req(0)).unwrap().unwrap();
            let pool = WarmWorkerPool::new(
                server_cmd,
                WarmWorkerPoolConfig {
                    max_workers: 1,
                    verify_sample_interval: Some(1),
                    ..WarmWorkerPoolConfig::default()
                },
            );
            let mut req1 = sample_req(1);
            req1.pass_fast = true;
            req1.no_cache = true;
            let _ = pool.execute_run(&store, &adapter, &req1, 1).unwrap();
            assert_eq!(pool.stats().verified_samples, 0);
            assert_eq!(pool.stats().verification_mismatches, 1);
            assert!(pool.is_disabled());
        }

        // 2. Identical event_hash + status=fail but different FailureFingerprint -> mismatch!
        {
            let dir = tempdir().unwrap();
            let store = RunStore::new(dir.path().join("runs"));
            let ev_text = "{\"step\":0,\"t\":0,\"tid\":\"T0\",\"kind\":\"RUN_START\",\"op\":\"start\",\"loc\":\"\",\"res\":\"\",\"detail\":\"x\"}\n";
            let shared_hash = compute_event_hash(ev_text.as_bytes());
            let warm_fail_server = format!(
                r#"
import sys, json, pathlib
ev = {ev_lit}
for line in sys.stdin:
    msg = json.loads(line.strip())
    if msg["op"] == "ping":
        print(json.dumps({{"op": "pong"}}), flush=True)
    elif msg["op"] == "run":
        cfg = msg["config"]
        run_dir = pathlib.Path(cfg["runDir"])
        (run_dir / "events.jsonl").write_text(ev, encoding="utf-8")
        print(json.dumps({{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"eventCount":1,"eventHash":"{shared_hash}","failure":{{"kind":"assertion","message":"AssertionError: warm","step":1,"thread":"T0"}}}}), flush=True)
    elif msg["op"] == "shutdown":
        break
"#,
                ev_lit = serde_json::to_string(ev_text).unwrap(),
            );
            let fresh_fail_oneshot = format!(
                r#"
import json, os, pathlib
cfg = json.loads(pathlib.Path(os.environ["REWIND_CONFIG"]).read_text())
run_dir = pathlib.Path(cfg["runDir"])
(run_dir / "events.jsonl").write_text({ev_lit}, encoding="utf-8")
(run_dir / ".worker_result.json").write_text(json.dumps({{
    "status": "fail",
    "exitCode": 1,
    "steps": 1,
    "virtualTimeNs": 0,
    "eventCount": 1,
    "eventHash": "{shared_hash}",
    "failure": {{"kind": "assertion", "message": "ValueError: cold", "step": 1, "thread": "T0"}},
}}), encoding="utf-8")
"#,
                ev_lit = serde_json::to_string(ev_text).unwrap(),
            );

            let adapter = MockWarmAdapter {
                python: py,
                server_script: warm_fail_server,
                oneshot_script: fresh_fail_oneshot,
                enable_server: true,
            };
            let server_cmd = adapter.build_server_command(&sample_req(0)).unwrap().unwrap();
            let pool = WarmWorkerPool::new(
                server_cmd,
                WarmWorkerPoolConfig {
                    max_workers: 1,
                    verify_sample_interval: None,
                    verify_non_pass: true,
                    ..WarmWorkerPoolConfig::default()
                },
            );
            let mut req = sample_req(0);
            req.no_cache = true;
            let out = pool.execute_run(&store, &adapter, &req, 0).unwrap();
            assert_eq!(out.record.failure.as_ref().map(|f| f.message.as_str()), Some("ValueError: cold"));
            assert_eq!(pool.stats().verified_samples, 0);
            assert_eq!(pool.stats().verification_mismatches, 1);
            assert!(pool.is_disabled());
        }
    }

    #[test]
    fn python_fork_server_pool_bypasses_cross_seed_pythonhashseed_mismatch() {
        let Some(py) = python_bin() else {
            return;
        };
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let warm_seeds_log = dir.path().join("warm_seeds.log");
        let cold_seeds_log = dir.path().join("cold_seeds.log");
        let warm_log_str = warm_seeds_log.to_string_lossy().replace('\\', "\\\\");
        let cold_log_str = cold_seeds_log.to_string_lossy().replace('\\', "\\\\");

        // Server mirrors rewindpy.fork_server: announces startup PYTHONHASHSEED in pong["pythonHashSeed"]
        // and records actual runtime PYTHONHASHSEED when a run arrives.
        let fork_server_stub = format!(
            r#"
import sys, json, os, pathlib, hashlib
startup = os.environ.get("PYTHONHASHSEED")
log = pathlib.Path("{warm_log_str}")
for line in sys.stdin:
    msg = json.loads(line.strip())
    op = msg.get("op")
    if op == "ping":
        print(json.dumps({{"op": "pong", "type": "pong", "ok": True, "pythonHashSeed": startup}}), flush=True)
    elif op == "run":
        cfg = msg["config"]
        run_dir = pathlib.Path(cfg["runDir"])
        with log.open("a") as f:
            f.write(f"{{cfg['seed']}}:{{startup}}\n")
        ev = json.dumps({{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"hs=" + str(startup),"detail":"ok"}}, separators=(",", ":")) + "\n"
        h = "sha256:" + hashlib.sha256(ev.encode("utf-8")).hexdigest()
        (run_dir / "events.jsonl").write_text(ev, encoding="utf-8")
        print(json.dumps({{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"eventCount":1,"eventHash":h,"failure":None}}), flush=True)
    elif op == "shutdown":
        break
"#
        );

        let cold_script = format!(
            r#"
import json, os, pathlib, hashlib
cfg = json.loads(pathlib.Path(os.environ["REWIND_CONFIG"]).read_text())
run_dir = pathlib.Path(cfg["runDir"])
hs = os.environ.get("PYTHONHASHSEED")
log = pathlib.Path("{cold_log_str}")
with log.open("a") as f:
    f.write(f"{{cfg['seed']}}:{{hs}}\n")
ev = json.dumps({{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"hs=" + str(hs),"detail":"ok"}}, separators=(",", ":")) + "\n"
h = "sha256:" + hashlib.sha256(ev.encode("utf-8")).hexdigest()
(run_dir / "events.jsonl").write_text(ev, encoding="utf-8")
(run_dir / ".worker_result.json").write_text(json.dumps({{
    "status": "pass",
    "exitCode": 0,
    "steps": 1,
    "virtualTimeNs": 0,
    "eventCount": 1,
    "eventHash": h,
    "failure": None,
}}), encoding="utf-8")
"#
        );

        struct SeededPyAdapter {
            py: String,
            server_script: String,
            cold_script: String,
            include_env_on_server: bool,
        }
        impl WorkerAdapter for SeededPyAdapter {
            fn build_command(
                &self,
                req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                Ok(WorkerCommand {
                    program: self.py.clone(),
                    args: vec!["-c".to_string(), self.cold_script.clone()],
                    env: vec![(
                        "PYTHONHASHSEED".to_string(),
                        SplitMix64::python_hash_seed(req.seed).to_string(),
                    )],
                    cwd: None,
                })
            }

            fn build_server_command(&self, req: &RunRequest) -> Result<Option<WorkerCommand>> {
                let mut env = Vec::new();
                if self.include_env_on_server {
                    env.push((
                        "PYTHONHASHSEED".to_string(),
                        SplitMix64::python_hash_seed(req.seed).to_string(),
                    ));
                }
                Ok(Some(WorkerCommand {
                    program: self.py.clone(),
                    args: vec![
                        "-u".to_string(),
                        "-c".to_string(),
                        self.server_script.clone(),
                        "-m".to_string(),
                        "rewindpy.fork_server".to_string(),
                    ],
                    env,
                    cwd: None,
                }))
            }
        }

        // 1. Server command with startup PYTHONHASHSEED for seed 0:
        //    - Seed 0 matches -> runs warm
        //    - Seed 1 differs -> bypasses cross-seed pooling cleanly to cold worker with seed 1's PYTHONHASHSEED
        //    - Seed 0 again -> reuses warm pool
        let adapter = SeededPyAdapter {
            py: py.clone(),
            server_script: fork_server_stub.clone(),
            cold_script: cold_script.clone(),
            include_env_on_server: true,
        };
        let server_cmd = adapter.build_server_command(&sample_req(0)).unwrap().unwrap();
        let pool = WarmWorkerPool::new(
            server_cmd,
            WarmWorkerPoolConfig {
                max_workers: 1,
                verify_sample_interval: None,
                ..WarmWorkerPoolConfig::default()
            },
        );
        for (idx, seed) in [0_u64, 1, 0].into_iter().enumerate() {
            let mut req = sample_req(seed);
            req.no_cache = true;
            let out = pool.execute_run(&store, &adapter, &req, idx).unwrap();
            assert_eq!(out.record.status, RunStatus::Pass);
        }
        let stats = pool.stats();
        assert_eq!(stats.warm_runs, 2);
        assert_eq!(stats.fallback_runs, 1);
        assert!(!pool.is_disabled());

        let expected0 = SplitMix64::python_hash_seed(0).to_string();
        let expected1 = SplitMix64::python_hash_seed(1).to_string();
        assert_eq!(
            fs::read_to_string(&warm_seeds_log).unwrap(),
            format!("0:{expected0}\n0:{expected0}\n")
        );
        assert_eq!(
            fs::read_to_string(&cold_seeds_log).unwrap(),
            format!("1:{expected1}\n")
        );

        // 2. Even if server_cmd.env omitted PYTHONHASHSEED, pong["pythonHashSeed"]: null mismatches
        //    requested PYTHONHASHSEED and bypasses to cold execution.
        let _ = fs::remove_file(&warm_seeds_log);
        let _ = fs::remove_file(&cold_seeds_log);
        let adapter_no_env = SeededPyAdapter {
            py,
            server_script: fork_server_stub,
            cold_script,
            include_env_on_server: false,
        };
        let server_cmd2 = adapter_no_env
            .build_server_command(&sample_req(0))
            .unwrap()
            .unwrap();
        let pool2 = WarmWorkerPool::new(
            server_cmd2,
            WarmWorkerPoolConfig {
                max_workers: 1,
                verify_sample_interval: None,
                ..WarmWorkerPoolConfig::default()
            },
        );
        let mut req0 = sample_req(0);
        req0.no_cache = true;
        let out_null = pool2.execute_run(&store, &adapter_no_env, &req0, 0).unwrap();
        assert_eq!(out_null.record.status, RunStatus::Pass);
        assert_eq!(pool2.stats().warm_runs, 0);
        assert_eq!(pool2.stats().fallback_runs, 1);
        assert!(!warm_seeds_log.exists());
        assert_eq!(
            fs::read_to_string(&cold_seeds_log).unwrap(),
            format!("0:{expected0}\n")
        );
    }

    #[test]
    fn warm_worker_contradictory_pass_recovered_on_teardown_exit_is_rejected() {
        let Some(py) = python_bin() else {
            return;
        };
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let ev_text = "{\"step\":0,\"t\":0,\"tid\":\"T0\",\"kind\":\"RUN_START\",\"op\":\"start\",\"loc\":\"\",\"res\":\"\",\"detail\":\"ok\"}\n";
        let shared_hash = compute_event_hash(ev_text.as_bytes());
        let server_script = format!(
            r#"
import sys, json, pathlib
ev = {ev_lit}
for line in sys.stdin:
    msg = json.loads(line.strip())
    if msg["op"] == "ping":
        print(json.dumps({{"op": "pong"}}), flush=True)
    elif msg["op"] == "run":
        cfg = msg["config"]
        run_dir = pathlib.Path(cfg["runDir"])
        (run_dir / "events.jsonl").write_text(ev, encoding="utf-8")
        # Write a contradictory Pass result with non-zero exitCode, then die before RPC reply
        # so the warm teardown recovery path reads .worker_result.json.
        (run_dir / ".worker_result.json").write_text(json.dumps({{
            "status": "pass",
            "exitCode": 2,
            "steps": 1,
            "virtualTimeNs": 100,
            "eventCount": 1,
            "eventHash": "{shared_hash}",
            "failure": None,
        }}), encoding="utf-8")
        sys.exit(0)
"#,
            ev_lit = serde_json::to_string(ev_text).unwrap(),
        );
        let cold_script = format!(
            r#"
import json, os, pathlib
cfg = json.loads(pathlib.Path(os.environ["REWIND_CONFIG"]).read_text())
run_dir = pathlib.Path(cfg["runDir"])
(run_dir / "events.jsonl").write_text({ev_lit}, encoding="utf-8")
(run_dir / ".worker_result.json").write_text(json.dumps({{
    "status": "error",
    "exitCode": 2,
    "steps": 0,
    "virtualTimeNs": 0,
    "failure": {{"kind": "nonzero_exit", "message": "teardown crashed"}}
}}), encoding="utf-8")
"#,
            ev_lit = serde_json::to_string(ev_text).unwrap(),
        );
        let adapter = MockWarmAdapter {
            python: py,
            server_script,
            oneshot_script: cold_script,
            enable_server: true,
        };
        let server_cmd = adapter.build_server_command(&sample_req(0)).unwrap().unwrap();
        let pool = WarmWorkerPool::new(
            server_cmd,
            WarmWorkerPoolConfig {
                max_workers: 1,
                verify_sample_interval: None,
                verify_non_pass: true,
                ..WarmWorkerPoolConfig::default()
            },
        );
        let mut req = sample_req(0);
        req.no_cache = true;
        let out = pool.execute_run(&store, &adapter, &req, 0).unwrap();
        assert_ne!(out.record.status, RunStatus::Pass);
        assert_ne!(out.record.exit_code, 0);
        assert_ne!(
            crate::schema::classify_outcome(&out.record),
            crate::schema::OutcomeClass::TargetPass
        );
        assert_eq!(pool.stats().retired_workers, 1);
    }

    #[test]
    fn warm_worker_persists_durable_cp_instead_of_ephemeral_argfile() {
        let Some(py) = python_bin() else {
            return;
        };
        let _no_cache_guard = crate::runner::tests::lock_clear_no_cache();
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let argfile = dir.path().join("rewind-99-1-deadbeef00001111.args");
        let cp = "/opt/a.jar:/opt/with space/b.jar";
        fs::write(&argfile, format!("-cp \"{cp}\"\n")).unwrap();

        let ev_text = "{\"step\":0,\"t\":0,\"tid\":\"T0\",\"kind\":\"RUN_START\",\"op\":\"start\",\"loc\":\"\",\"res\":\"\",\"detail\":\"ok\"}\n";
        let shared_hash = compute_event_hash(ev_text.as_bytes());
        let server_script = format!(
            r#"
import sys, json, pathlib
ev = {ev_lit}
for line in sys.stdin:
    msg = json.loads(line.strip())
    if msg["op"] == "ping":
        req_id = msg.get("requestId")
        resp = {{"op": "pong"}}
        if req_id is not None:
            resp["requestId"] = req_id
        print(json.dumps(resp), flush=True)
    elif msg["op"] == "run":
        cfg = msg["config"]
        run_dir = pathlib.Path(cfg["runDir"])
        (run_dir / "events.jsonl").write_text(ev, encoding="utf-8")
        (run_dir / "schedule.bin").write_bytes(b"RWSCHED")
        print(json.dumps({{
            "op": "result",
            "reusable": True,
            "result": {{
                "status": "pass",
                "exitCode": 0,
                "steps": 1,
                "virtualTimeNs": 100,
                "eventCount": 1,
                "eventHash": "{shared_hash}",
                "targetReached": True,
                "targetEntry": True,
                "validCompletion": True,
                "failure": None,
            }}
        }}), flush=True)
    elif msg["op"] == "shutdown":
        break
"#,
            ev_lit = serde_json::to_string(ev_text).unwrap(),
        );
        let server_cmd = WorkerCommand {
            program: py,
            args: vec![
                "-u".to_string(),
                "-c".to_string(),
                server_script,
                format!("@{}", argfile.display()),
                "--server".to_string(),
            ],
            env: Vec::new(),
            cwd: None,
        };

        struct DummyNoFallbackAdapter {
            server_cmd: WorkerCommand,
        }
        impl WorkerAdapter for DummyNoFallbackAdapter {
            fn build_command(&self, _: &RunRequest, _: &Path, _: &Path) -> Result<WorkerCommand> {
                unreachable!("warm run must not fall back in this test")
            }
            fn build_server_command(&self, _: &RunRequest) -> Result<Option<WorkerCommand>> {
                Ok(Some(self.server_cmd.clone()))
            }
            fn launch_fingerprint(&self, _: &RunRequest) -> String {
                "warm-argfile-test".to_string()
            }
        }

        let adapter = DummyNoFallbackAdapter {
            server_cmd: server_cmd.clone(),
        };
        let pool = WarmWorkerPool::new(
            server_cmd,
            WarmWorkerPoolConfig {
                max_workers: 1,
                verify_sample_interval: None,
                verify_non_pass: true,
                ..WarmWorkerPoolConfig::default()
            },
        );
        assert_eq!(pool.server_command_vec().iter().filter(|a| *a == "-cp").count(), 1);
        assert!(pool.server_command_vec().windows(2).any(|w| w == ["-cp", cp]));

        let mut req = sample_req(0);
        req.no_cache = false;
        let out = pool.execute_run(&store, &adapter, &req, 0).unwrap();
        assert!(!out.cache_hit);
        assert_eq!(pool.stats().warm_runs, 1);
        assert!(out.record.command.windows(2).any(|w| w == ["-cp", cp]));
        assert!(out
            .record
            .command
            .iter()
            .all(|a| !crate::runner::is_rewind_argfile_token(a)));

        // Remove the ephemeral `.args` file and the source run directory; cache hit still has `-cp`.
        let _ = fs::remove_file(&argfile);
        let _ = store.delete_run(&out.record.run_id);
        let hit = pool.execute_run(&store, &adapter, &req, 1).unwrap();
        assert!(hit.cache_hit);
        assert!(hit.record.command.windows(2).any(|w| w == ["-cp", cp]));
        assert!(hit
            .record
            .command
            .iter()
            .all(|a| !crate::runner::is_rewind_argfile_token(a)));
    }

    #[test]
    fn unsampled_warm_pass_does_not_satisfy_cold_or_no_warm_pool_cache_lookup() {
        let Some(py) = python_bin() else {
            return;
        };
        let _no_cache_guard = crate::runner::tests::lock_clear_no_cache();
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let cold_marker = dir.path().join("cold_calls.txt");

        let ev_text = "{\"step\":0,\"t\":0,\"tid\":\"T0\",\"kind\":\"RUN_START\",\"op\":\"start\",\"loc\":\"\",\"res\":\"\",\"detail\":\"ok\"}\n";
        let shared_hash = compute_event_hash(ev_text.as_bytes());
        let server_script = format!(
            r#"
import sys, json, pathlib
ev = {ev_lit}
for line in sys.stdin:
    msg = json.loads(line.strip())
    if msg["op"] == "ping":
        resp = {{"op": "pong"}}
        if msg.get("requestId") is not None:
            resp["requestId"] = msg["requestId"]
        print(json.dumps(resp), flush=True)
    elif msg["op"] == "run":
        cfg = msg["config"]
        run_dir = pathlib.Path(cfg["runDir"])
        (run_dir / "events.jsonl").write_text(ev, encoding="utf-8")
        (run_dir / "schedule.bin").write_bytes(b"RWSCHED")
        print(json.dumps({{
            "op": "result",
            "reusable": True,
            "result": {{
                "status": "pass",
                "exitCode": 0,
                "steps": 1,
                "virtualTimeNs": 100,
                "eventCount": 1,
                "eventHash": "{shared_hash}",
                "targetReached": True,
                "targetEntry": True,
                "validCompletion": True,
                "failure": None,
            }}
        }}), flush=True)
    elif msg["op"] == "shutdown":
        break
"#,
            ev_lit = serde_json::to_string(ev_text).unwrap(),
        );
        let oneshot_script = format!(
            r#"
import json, os, pathlib
cfg = json.loads(pathlib.Path(os.environ["REWIND_CONFIG"]).read_text())
run_dir = pathlib.Path(cfg["runDir"])
with open({marker_lit}, "a", encoding="utf-8") as f:
    f.write("cold\n")
(run_dir / "events.jsonl").write_text({ev_lit}, encoding="utf-8")
(run_dir / "schedule.bin").write_bytes(b"RWSCHED")
(run_dir / ".worker_result.json").write_text(json.dumps({{
    "status": "pass",
    "exitCode": 0,
    "steps": 1,
    "virtualTimeNs": 100,
    "eventCount": 1,
    "eventHash": "{shared_hash}",
    "targetReached": True,
    "targetEntry": True,
    "validCompletion": True,
    "failure": None,
}}), encoding="utf-8")
"#,
            marker_lit = serde_json::to_string(&cold_marker.to_string_lossy().into_owned()).unwrap(),
            ev_lit = serde_json::to_string(ev_text).unwrap(),
        );

        let adapter = MockWarmAdapter {
            python: py,
            server_script,
            oneshot_script,
            enable_server: true,
        };
        let server_cmd = adapter.build_server_command(&sample_req(0)).unwrap().unwrap();
        let pool = WarmWorkerPool::new(
            server_cmd,
            WarmWorkerPoolConfig {
                max_workers: 1,
                verify_sample_interval: None, // unsampled warm pass
                verify_non_pass: true,
                ..WarmWorkerPoolConfig::default()
            },
        );

        let mut req_warm = sample_req(0);
        req_warm.no_cache = false;
        req_warm.no_warm_pool = false;
        let out_warm = pool.execute_run(&store, &adapter, &req_warm, 0).unwrap();
        assert!(!out_warm.cache_hit);
        assert_eq!(pool.stats().warm_runs, 1);
        assert!(!cold_marker.exists());

        // Repeat warm run hits the warm pass cache.
        let hit_warm = pool.execute_run(&store, &adapter, &req_warm, 1).unwrap();
        assert!(hit_warm.cache_hit);
        assert_eq!(pool.stats().warm_runs, 1);
        assert!(!cold_marker.exists());

        // A `--no-warm-pool` / cold run for the same seed must NOT consume the unsampled warm pass.
        let mut req_cold = sample_req(0);
        req_cold.no_cache = false;
        req_cold.no_warm_pool = true;
        let out_cold = crate::runner::execute_single_run_detailed(&store, &adapter, &req_cold).unwrap();
        assert!(!out_cold.cache_hit, "cold run must miss unsampled warm cache entry");
        assert_eq!(fs::read_to_string(&cold_marker).unwrap(), "cold\n");
    }

    #[test]
    fn v_rust_02_warm_pool_resolves_ambient_clock_overrides_and_replays_after_env_unset() {
        let Some(py) = python_bin() else {
            return;
        };
        let _no_cache_guard = crate::runner::tests::lock_clear_no_cache();

        struct EnvRestore<'a> {
            saved: Vec<(&'a str, Option<std::ffi::OsString>)>,
        }
        impl Drop for EnvRestore<'_> {
            fn drop(&mut self) {
                for (k, v) in self.saved.drain(..) {
                    match v {
                        Some(val) => std::env::set_var(k, val),
                        None => std::env::remove_var(k),
                    }
                }
            }
        }
        let keys = [
            "REWIND_CLOCK_EPOCH_MS",
            "REWIND_CLOCK_EPOCH_NS",
            "REWIND_VIRTUAL_EPOCH_MS",
            "REWIND_CLOCK_EPOCH_PRESET",
            "REWIND_SLEEP_SCALE",
        ];
        let _restore = EnvRestore {
            saved: keys.iter().map(|&k| (k, std::env::var_os(k))).collect(),
        };
        for &k in &keys {
            std::env::remove_var(k);
        }

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let ev_text = "{\"step\":0,\"t\":0,\"tid\":\"T0\",\"kind\":\"RUN_START\",\"op\":\"start\",\"loc\":\"\",\"res\":\"\",\"detail\":\"ok\"}\n";
        let shared_hash = compute_event_hash(ev_text.as_bytes());
        let server_script = format!(
            r#"
import sys, json, pathlib
ev = {ev_lit}
for line in sys.stdin:
    msg = json.loads(line.strip())
    if msg["op"] == "ping":
        resp = {{"op": "pong"}}
        if msg.get("requestId") is not None:
            resp["requestId"] = msg["requestId"]
        print(json.dumps(resp), flush=True)
    elif msg["op"] == "run":
        cfg = msg["config"]
        env = msg.get("env", {{}})
        run_dir = pathlib.Path(cfg["runDir"])
        (run_dir / "events.jsonl").write_text(ev, encoding="utf-8")
        (run_dir / "schedule.bin").write_bytes(b"RWSCHED")
        (run_dir / "warm_seen.json").write_text(json.dumps({{
            "env": {{
                "REWIND_CLOCK_EPOCH_MS": env.get("REWIND_CLOCK_EPOCH_MS"),
                "REWIND_CLOCK_EPOCH_NS": env.get("REWIND_CLOCK_EPOCH_NS"),
                "REWIND_VIRTUAL_EPOCH_MS": env.get("REWIND_VIRTUAL_EPOCH_MS"),
                "REWIND_SLEEP_SCALE": env.get("REWIND_SLEEP_SCALE"),
            }},
            "clockEpoch": cfg.get("clockEpoch"),
        }}), encoding="utf-8")
        print(json.dumps({{
            "op": "result",
            "reusable": True,
            "result": {{
                "status": "fail",
                "exitCode": 1,
                "steps": 1,
                "virtualTimeNs": 100,
                "eventCount": 1,
                "eventHash": "{shared_hash}",
                "targetReached": True,
                "targetEntry": True,
                "validCompletion": True,
                "failure": {{
                    "kind": "assertion",
                    "message": "AssertionError: epoch mismatch",
                    "step": 1,
                    "thread": "T0",
                    "location": {{"file": "ClockTest.java", "line": 12, "function": "testEpoch"}}
                }}
            }}
        }}), flush=True)
    elif msg["op"] == "shutdown":
        break
"#,
            ev_lit = serde_json::to_string(ev_text).unwrap(),
        );
        let oneshot_script = format!(
            r#"
import json, os, pathlib
cfg = json.loads(pathlib.Path(os.environ["REWIND_CONFIG"]).read_text())
run_dir = pathlib.Path(cfg["runDir"])
(run_dir / "events.jsonl").write_text({ev_lit}, encoding="utf-8")
(run_dir / "schedule.bin").write_bytes(b"RWSCHED")
(run_dir / "cold_seen.json").write_text(json.dumps({{
    "envEpochMs": os.environ.get("REWIND_CLOCK_EPOCH_MS"),
    "envVirtualMs": os.environ.get("REWIND_VIRTUAL_EPOCH_MS"),
    "envSleepScale": os.environ.get("REWIND_SLEEP_SCALE"),
    "cfgClockEpochMs": cfg.get("clockEpochMs"),
    "cfgClockEpoch": cfg.get("clockEpoch"),
}}), encoding="utf-8")
(run_dir / ".worker_result.json").write_text(json.dumps({{
    "status": "fail",
    "exitCode": 1,
    "steps": 1,
    "virtualTimeNs": 100,
    "eventCount": 1,
    "eventHash": "{shared_hash}",
    "targetReached": True,
    "targetEntry": True,
    "validCompletion": True,
    "failure": {{
        "kind": "assertion",
        "message": "AssertionError: epoch mismatch",
        "step": 1,
        "thread": "T0",
        "location": {{"file": "ClockTest.java", "line": 12, "function": "testEpoch"}}
    }}
}}), encoding="utf-8")
"#,
            ev_lit = serde_json::to_string(ev_text).unwrap(),
        );

        let adapter = MockWarmAdapter {
            python: py,
            server_script,
            oneshot_script,
            enable_server: true,
        };
        let mut req = sample_req(0);
        req.runtime = RuntimeKind::Jvm;
        req.target = "ClockTest#testEpoch".to_string();
        req.target_kind = "junit".to_string();
        req.no_cache = false;

        let server_cmd = adapter.build_server_command(&req).unwrap().unwrap();
        let pool = WarmWorkerPool::new(
            server_cmd,
            WarmWorkerPoolConfig {
                max_workers: 1,
                verify_sample_interval: None,
                verify_non_pass: true,
                ..WarmWorkerPoolConfig::default()
            },
        );

        // Set ambient clock overrides (as a user would via REWIND_CLOCK_EPOCH_MS before running check).
        std::env::set_var("REWIND_CLOCK_EPOCH_MS", "1750000000123");
        std::env::set_var("REWIND_CLOCK_EPOCH_PRESET", "y2038");
        std::env::set_var("REWIND_SLEEP_SCALE", "0x");

        let out = pool.execute_run(&store, &adapter, &req, 0).unwrap();
        assert!(!out.cache_hit);
        assert_eq!(pool.stats().warm_runs, 1);
        assert_eq!(
            out.record.perturbations.clock_epoch_ms,
            Some(1_750_000_000_123)
        );
        assert_eq!(
            out.record.perturbations.clock_epoch,
            Some(crate::schema::ClockEpoch::Y2038)
        );
        assert_eq!(
            out.record.perturbations.sleep_scale_factor.as_deref(),
            Some("0x")
        );

        let (_, run_dir) = store.resolve_run(&out.record.run_id).unwrap();
        let warm_seen: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(run_dir.join("warm_seen.json")).unwrap())
                .unwrap();
        assert_eq!(warm_seen["env"]["REWIND_CLOCK_EPOCH_MS"], "1750000000123");
        assert_eq!(
            warm_seen["env"]["REWIND_CLOCK_EPOCH_NS"],
            "1750000000123000000"
        );
        assert_eq!(
            warm_seen["env"]["REWIND_VIRTUAL_EPOCH_MS"],
            "1750000000123"
        );
        assert_eq!(warm_seen["env"]["REWIND_SLEEP_SCALE"], "0x");
        assert_eq!(warm_seen["clockEpoch"], "y2038");

        // Unset ambient env vars before replay and confirm recorded run.json + launch_policy.json
        // preserve clockEpochMs and ambient overrides for deterministic replay.
        for &k in &keys {
            std::env::remove_var(k);
        }
        let policy = crate::runner::load_recorded_launch_policy(&out.record, Some(&run_dir));
        assert_eq!(policy.clock_epoch_ms, Some(1_750_000_000_123));

        let mut replay_req = req.clone();
        replay_req.mode = RunMode::Replay {
            parent_run_id: out.record.run_id.clone(),
            parent_dir: run_dir.clone(),
        };
        replay_req.perturbations = out.record.perturbations.clone();
        replay_req.no_cache = true;
        replay_req.no_warm_pool = true;
        let replay_out =
            crate::runner::execute_single_run_detailed(&store, &adapter, &replay_req).unwrap();
        assert_eq!(
            replay_out.record.perturbations.clock_epoch_ms,
            Some(1_750_000_000_123)
        );
        let (_, replay_dir) = store.resolve_run(&replay_out.record.run_id).unwrap();
        let cold_seen: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(replay_dir.join("cold_seen.json")).unwrap())
                .unwrap();
        assert_eq!(cold_seen["envEpochMs"], "1750000000123");
        assert_eq!(cold_seen["envVirtualMs"], "1750000000123");
        assert_eq!(cold_seen["envSleepScale"], "0x");
        assert_eq!(cold_seen["cfgClockEpochMs"], 1_750_000_000_123_i64);
        assert_eq!(cold_seen["cfgClockEpoch"], "y2038");
    }

    #[cfg(unix)]
    #[test]
    fn ag_rust_07_warm_worker_ping_and_run_reject_overflow_timeout_without_panicking() {
        let cmd = WorkerCommand {
            program: "/bin/sh".to_string(),
            args: vec![
                "-c".to_string(),
                "while IFS= read -r line; do case \"$line\" in *ping*) printf '{\"op\":\"pong\"}\\n' ;; esac; done".to_string(),
            ],
            env: Vec::new(),
            cwd: None,
        };
        let mut client = WarmWorkerClient::spawn_with_timeout(&cmd, u64::MAX).unwrap();
        // Depending on platform Instant bounds, Duration::from_millis(u64::MAX) may fit in
        // Instant (Timespec i64 secs -> Ok) or overflow (None -> Err), but must never panic.
        if let Err(ping_err) = client.ping() {
            assert!(
                ping_err.to_string().contains("exceeds representable Instant"),
                "{ping_err}"
            );
        }
        join_thread_bounded(std::thread::spawn(|| {}), Duration::from_secs(u64::MAX));

        let mut client2 = WarmWorkerClient::spawn_with_timeout(&cmd, 5_000).unwrap();
        client2.ping().unwrap();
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
            pass_fast: true,
            first_concurrent_step: None,
            last_concurrent_step: None,
            pct_horizon: None,
            conflict_sites: Vec::new(),
            forced_step: None,
            forced_tid: None,
            record_branch_points: false,
            turbo_prefix_until_step: None,
            protocol_version: Some(crate::schema::CLI_PROTOCOL_VERSION),
        };
        let run_err = client2
            .run_reply(&cfg, &BTreeMap::new(), Duration::from_secs(u64::MAX))
            .expect_err("Duration::from_secs(u64::MAX) must return Err, not panic");
        assert!(
            run_err.to_string().contains("exceeds representable Instant"),
            "{run_err}"
        );
    }
}
