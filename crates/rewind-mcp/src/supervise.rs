//! Supervised child processes for tool calls: every CLI child runs in its own
//! process group, is polled against the calling thread's cancel token, and on
//! cancellation or deadline the whole process tree is terminated (SIGTERM,
//! then SIGKILL after a short grace). The rewind CLI starts each worker JVM in
//! a process group of its own, so killing only our child's group would orphan
//! them; the tree is therefore snapshotted with `ps` and every descendant and
//! descendant group is signalled too.

use std::cell::RefCell;
use std::io::Read;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Why a supervised call was stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    Cancelled,
    Timeout,
}

impl Stop {
    pub fn kind(self) -> &'static str {
        match self {
            Stop::Cancelled => "cancelled",
            Stop::Timeout => "timeout",
        }
    }
}

/// Shared between the protocol loop (which stops) and the worker (which polls).
#[derive(Clone, Default)]
pub struct CancelToken(Arc<AtomicU8>);

impl CancelToken {
    pub fn stop(&self, why: Stop) {
        let code = match why {
            Stop::Cancelled => 1,
            Stop::Timeout => 2,
        };
        let _ = self.0.compare_exchange(0, code, Ordering::SeqCst, Ordering::SeqCst);
    }

    pub fn stopped(&self) -> Option<Stop> {
        match self.0.load(Ordering::SeqCst) {
            1 => Some(Stop::Cancelled),
            2 => Some(Stop::Timeout),
            _ => None,
        }
    }
}

thread_local! {
    static TOKEN: RefCell<Option<CancelToken>> = const { RefCell::new(None) };
}

/// Run `f` with `token` as the calling thread's cancel token.
pub fn with_token<R>(token: CancelToken, f: impl FnOnce() -> R) -> R {
    TOKEN.with(|t| *t.borrow_mut() = Some(token));
    let out = f();
    TOKEN.with(|t| *t.borrow_mut() = None);
    out
}

pub(crate) fn current_token() -> Option<CancelToken> {
    TOKEN.with(|t| t.borrow().clone())
}

/// Return the active stop reason if the calling tool thread was cancelled or timed out.
pub(crate) fn current_stop() -> Option<Stop> {
    current_token().and_then(|t| t.stopped())
}

/// Largest stdout kept from a child (a JSON report); more is an invalid output.
const STDOUT_CAP: usize = 256 * 1024 * 1024;
/// Stderr is only reported as a tail; keep this much of its end.
const STDERR_KEEP: usize = 64 * 1024;

pub struct Finished {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stdout_overflow: bool,
    pub stderr_tail: Vec<u8>,
}

pub enum RunError {
    Spawn(std::io::Error),
    Stopped {
        stop: Stop,
        stdout: Vec<u8>,
        stderr_tail: Vec<u8>,
    },
}

#[derive(Default)]
struct Sink {
    buf: Vec<u8>,
    overflow: bool,
    done: bool,
}

fn pump(mut src: impl Read + Send + 'static, keep_tail: bool, cap: usize) -> Arc<Mutex<Sink>> {
    let sink = Arc::new(Mutex::new(Sink::default()));
    let s = sink.clone();
    std::thread::spawn(move || {
        let mut chunk = [0u8; 64 * 1024];
        loop {
            match src.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let mut g = s.lock().unwrap();
                    g.buf.extend_from_slice(&chunk[..n]);
                    if g.buf.len() > cap {
                        g.overflow = true;
                        if keep_tail {
                            let cut = g.buf.len() - cap;
                            g.buf.drain(..cut);
                        } else {
                            g.buf.truncate(cap);
                        }
                    }
                }
            }
        }
        s.lock().unwrap().done = true;
    });
    sink
}

fn take(sink: &Arc<Mutex<Sink>>) -> (Vec<u8>, bool) {
    let mut g = sink.lock().unwrap();
    (std::mem::take(&mut g.buf), g.overflow)
}

/// After the child exits, wait briefly for the pipes to drain. A grandchild
/// that inherited a pipe (e.g. a daemon) must not hang the call forever.
fn drain(sinks: &[&Arc<Mutex<Sink>>]) {
    let until = Instant::now() + Duration::from_secs(2);
    while Instant::now() < until && !sinks.iter().all(|s| s.lock().unwrap().done) {
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Spawn `cmd` (stdin closed, output captured) and wait for it under the
/// calling thread's cancel token.
pub fn run(mut cmd: Command) -> Result<Finished, RunError> {
    if let Some(stop) = current_stop() {
        return Err(RunError::Stopped {
            stop,
            stdout: Vec::new(),
            stderr_tail: Vec::new(),
        });
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = cmd.spawn().map_err(RunError::Spawn)?;
    let out = pump(child.stdout.take().unwrap(), false, STDOUT_CAP);
    let err = pump(child.stderr.take().unwrap(), true, STDERR_KEEP);
    let token = current_token();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                drain(&[&out, &err]);
                let (stdout, stdout_overflow) = take(&out);
                return Ok(Finished {
                    status,
                    stdout,
                    stdout_overflow,
                    stderr_tail: take(&err).0,
                });
            }
            Ok(None) => {}
            Err(e) => {
                kill_tree(&mut child);
                return Err(RunError::Spawn(e));
            }
        }
        if let Some(stop) = token.as_ref().and_then(CancelToken::stopped) {
            kill_tree(&mut child);
            drain(&[&out, &err]);
            return Err(RunError::Stopped {
                stop,
                stdout: take(&out).0,
                stderr_tail: take(&err).0,
            });
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(unix)]
mod sys {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
        fn getpgrp() -> i32;
    }
    pub const SIGTERM: i32 = 15;
    pub const SIGKILL: i32 = 9;

    /// Signal a process (`pid > 0`) or a process group (`pid < 0`). Never our
    /// own group, init, or "every process".
    pub fn signal(pid: i32, sig: i32) {
        // SAFETY: kill(2)/getpgrp(2) take plain integers and have no memory effects.
        unsafe {
            if pid.abs() <= 1 || -pid == getpgrp() {
                return;
            }
            kill(pid, sig);
        }
    }
}

/// `(pid, pgid)` of every live descendant of `root`.
#[cfg(unix)]
fn descendants(root: i32) -> Vec<(i32, i32)> {
    let Ok(out) = Command::new("ps")
        .args(["-A", "-o", "pid=", "-o", "ppid=", "-o", "pgid="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    let rows: Vec<(i32, i32, i32)> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace().map(|x| x.parse::<i32>().ok());
            Some((it.next()??, it.next()??, it.next()??))
        })
        .collect();
    let mut found: Vec<(i32, i32)> = Vec::new();
    let mut frontier = vec![root];
    while let Some(parent) = frontier.pop() {
        for &(pid, ppid, pgid) in &rows {
            if ppid == parent && !found.iter().any(|(p, _)| *p == pid) {
                found.push((pid, pgid));
                frontier.push(pid);
            }
        }
    }
    found
}

#[cfg(unix)]
fn signal_tree(root: i32, tree: &[(i32, i32)], sig: i32) {
    sys::signal(-root, sig);
    for &(pid, pgid) in tree {
        sys::signal(-pgid, sig);
        sys::signal(pid, sig);
    }
}

/// Terminate the child's process group and every descendant (and their
/// groups): SIGTERM, a short grace, then SIGKILL; always reaps the child.
pub fn kill_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let root = child.id() as i32;
        let mut tree = descendants(root);
        signal_tree(root, &tree, sys::SIGTERM);
        let until = Instant::now() + grace();
        while Instant::now() < until {
            if matches!(child.try_wait(), Ok(Some(_))) && tree.iter().all(|(p, _)| !alive(*p)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        for extra in descendants(root) {
            if !tree.contains(&extra) {
                tree.push(extra);
            }
        }
        signal_tree(root, &tree, sys::SIGKILL);
    }
    #[cfg(not(unix))]
    {
        let _ = child.kill();
    }
    let _ = child.wait();
}

#[cfg(unix)]
fn alive(pid: i32) -> bool {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    // SAFETY: signal 0 only probes for existence.
    unsafe { kill(pid, 0) == 0 }
}

/// SIGTERM-to-SIGKILL grace (`REWIND_MCP_KILL_GRACE_MS`, default 2000).
fn grace() -> Duration {
    let ms = std::env::var("REWIND_MCP_KILL_GRACE_MS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(2000);
    Duration::from_millis(ms)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn stopping_kills_the_child_group_and_detached_grandchildren() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pids");
        // The grandchild moves into its own process group (like rewind's
        // worker JVMs), so only the tree walk can reach it.
        let script = format!(
            "perl -e 'setpgrp(0,0); exec \"sleep\", \"30\"' & echo $! > {p}; sleep 30 & wait",
            p = pidfile.display()
        );
        let mut cmd = Command::new("sh");
        cmd.args(["-c", &script]);
        let token = CancelToken::default();
        let stopper_token = token.clone();
        let pf = pidfile.clone();
        // Stop as soon as the detached grandchild exists (a condition, not a timer).
        let stopper = std::thread::spawn(move || {
            while std::fs::read_to_string(&pf).map_or(true, |s| s.trim().is_empty()) {
                std::thread::sleep(Duration::from_millis(5));
            }
            stopper_token.stop(Stop::Cancelled);
        });
        let res = with_token(token, || run(cmd));
        stopper.join().unwrap();
        match res {
            Err(RunError::Stopped { stop, .. }) => assert_eq!(stop, Stop::Cancelled),
            _ => panic!("expected Stopped"),
        }
        let grandchild: i32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // SIGKILLed; wait (bounded) for init to reap it.
        let until = Instant::now() + Duration::from_secs(10);
        while alive(grandchild) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!alive(grandchild), "detached grandchild {grandchild} survived");
    }
}
