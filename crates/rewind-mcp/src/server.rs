//! The stdio loop. Lines are read on their own thread (bounded in size), so
//! the server keeps answering `ping`, `tools/list` and cancellations while a
//! tool call runs. Tool calls execute one at a time on a worker thread, each
//! under a deadline; calls that arrive meanwhile queue in order.

use crate::protocol::{self, Incoming};
use crate::supervise::{self, CancelToken, Stop};
use serde_json::Value;
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

enum Event {
    Line(String),
    TooLong(usize),
    Eof,
    Done(u64, Value, String),
}

struct Pending {
    id: Value,
    name: String,
    args: Value,
    timeout_s: u64,
    enqueued_at: Instant,
}

struct DoneOnDrop {
    tx: Sender<Event>,
    seq: u64,
    id: Value,
    sent: bool,
}

impl Drop for DoneOnDrop {
    fn drop(&mut self) {
        if !self.sent {
            let panic_resp = serde_json::json!({
                "jsonrpc": "2.0",
                "id": self.id,
                "result": {
                    "content": [{
                        "type": "text",
                        "text": serde_json::json!({
                            "error": {
                                "kind": "tool_error",
                                "message": "tool worker panicked"
                            },
                            "next": []
                        }).to_string()
                    }],
                    "isError": true
                }
            })
            .to_string();
            let _ = self.tx.send(Event::Done(self.seq, self.id.clone(), panic_resp));
        }
    }
}

struct DrainingEntry {
    seq: u64,
    until: Instant,
}

struct Running {
    seq: u64,
    id: Value,
    token: CancelToken,
    deadline: Option<Instant>,
    timeout_s: u64,
    /// Set once stopped: why, and when to give up waiting for the worker.
    stopping: Option<(Stop, Instant)>,
}

fn deadline_after(base: Instant, timeout_s: u64) -> Option<Instant> {
    base.checked_add(Duration::from_secs(timeout_s))
}

fn next_dispatcher_wake(
    running: Option<&Running>,
    draining: &[DrainingEntry],
    queue: &VecDeque<Pending>,
) -> Option<Instant> {
    if let Some(r) = running {
        r.stopping.map(|(_, until)| until).or(r.deadline)
    } else if !draining.is_empty() {
        let min_drain = draining.iter().map(|d| d.until).min();
        let min_queue = queue
            .iter()
            .filter_map(|p| deadline_after(p.enqueued_at, p.timeout_s))
            .min();
        match (min_drain, min_queue) {
            (Some(d), Some(q)) => Some(d.min(q)),
            (Some(d), None) => Some(d),
            (None, Some(q)) => Some(q),
            (None, None) => None,
        }
    } else {
        None
    }
}

fn env_num(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .filter(|v| *v > 0)
        .unwrap_or(default)
}

/// Max bytes in one request line (`REWIND_MCP_MAX_REQUEST_BYTES`, default 8 MiB).
fn max_request_bytes() -> usize {
    env_num("REWIND_MCP_MAX_REQUEST_BYTES", 8 * 1024 * 1024) as usize
}

/// How long a stopped call may take to unwind (kill its process tree and
/// report) before the server answers for it and abandons the worker.
fn stop_grace() -> Duration {
    Duration::from_millis(env_num("REWIND_MCP_STOP_GRACE_MS", 10_000))
}

/// Bounded extra drain window after `stop_grace` before evicting a wedged
/// abandoned worker so it cannot permanently block subsequent tool calls
/// (`REWIND_MCP_DRAIN_GRACE_MS`, default 10s).
fn drain_grace() -> Duration {
    Duration::from_millis(env_num("REWIND_MCP_DRAIN_GRACE_MS", 10_000))
}

/// Read one `\n`-terminated line without buffering more than `cap` bytes.
/// `Some(Err(len))` reports an over-long line (consumed and discarded).
fn read_line_bounded<R: BufRead>(
    r: &mut R,
    cap: usize,
) -> std::io::Result<Option<Result<String, usize>>> {
    let mut buf = Vec::new();
    let mut total = 0usize;
    let mut over = false;
    loop {
        let avail = r.fill_buf()?;
        if avail.is_empty() {
            return Ok(match (total, over) {
                (0, _) => None,
                (n, true) => Some(Err(n)),
                _ => Some(Ok(String::from_utf8_lossy(&buf).into_owned())),
            });
        }
        let (n, done) = match avail.iter().position(|&b| b == b'\n') {
            Some(i) => (i + 1, true),
            None => (avail.len(), false),
        };
        total += n;
        if !over {
            if buf.len() + n > cap {
                over = true;
                buf = Vec::new();
            } else {
                buf.extend_from_slice(&avail[..n]);
            }
        }
        r.consume(n);
        if done {
            return Ok(Some(if over {
                Err(total)
            } else {
                Ok(String::from_utf8_lossy(&buf).into_owned())
            }));
        }
    }
}

fn start_with<F>(seq: u64, p: Pending, tx: &Sender<Event>, exec: &Arc<F>) -> Running
where
    F: Fn(Value, String, Value, CancelToken) -> String + Send + Sync + 'static,
{
    let token = CancelToken::default();
    let worker_token = token.clone();
    let exec_token = token.clone();
    let exec = Arc::clone(exec);
    let tx = tx.clone();
    let id = p.id.clone();
    std::thread::spawn(move || {
        let mut guard = DoneOnDrop {
            tx: tx.clone(),
            seq,
            id: p.id.clone(),
            sent: false,
        };
        let resp = supervise::with_token(worker_token, || {
            exec(p.id.clone(), p.name, p.args, exec_token)
        });
        guard.sent = true;
        let _ = tx.send(Event::Done(seq, p.id, resp));
    });
    Running {
        seq,
        id,
        token,
        deadline: deadline_after(Instant::now(), p.timeout_s),
        timeout_s: p.timeout_s,
        stopping: None,
    }
}

fn stop(r: &mut Running, why: Stop, grace: Duration) {
    if r.stopping.is_none() {
        r.token.stop(why);
        let until = Instant::now()
            .checked_add(grace)
            .unwrap_or_else(Instant::now);
        r.stopping = Some((why, until));
    }
}

/// Serve JSON-RPC over `input`/`out` until input ends and all calls finished.
pub fn serve(input: impl Read + Send + 'static, out: impl Write) {
    serve_with_graces(input, out, stop_grace(), drain_grace(), |id, name, args, _token| {
        protocol::execute_call(id, &name, args)
    });
}

#[cfg_attr(not(test), allow(dead_code))]
fn serve_with<F>(input: impl Read + Send + 'static, out: impl Write, exec: F)
where
    F: Fn(Value, String, Value, CancelToken) -> String + Send + Sync + 'static,
{
    serve_with_graces(input, out, stop_grace(), drain_grace(), exec);
}

#[cfg_attr(not(test), allow(dead_code))]
fn serve_with_grace<F>(
    input: impl Read + Send + 'static,
    out: impl Write,
    grace: Duration,
    exec: F,
) where
    F: Fn(Value, String, Value, CancelToken) -> String + Send + Sync + 'static,
{
    serve_with_graces(input, out, grace, grace.saturating_mul(6), exec);
}

fn serve_with_graces<F>(
    input: impl Read + Send + 'static,
    mut out: impl Write,
    grace: Duration,
    drain_window: Duration,
    exec: F,
) where
    F: Fn(Value, String, Value, CancelToken) -> String + Send + Sync + 'static,
{
    let exec = Arc::new(exec);
    let (tx, rx) = mpsc::channel::<Event>();
    let cap = max_request_bytes();
    let reader_tx = tx.clone();
    std::thread::spawn(move || {
        let mut input = BufReader::new(input);
        loop {
            let ev = match read_line_bounded(&mut input, cap) {
                Ok(Some(Ok(line))) => Event::Line(line),
                Ok(Some(Err(len))) => Event::TooLong(len),
                Ok(None) => Event::Eof,
                Err(err) => {
                    eprintln!("rewind-mcp read error: {err}");
                    Event::Eof
                }
            };
            let eof = matches!(ev, Event::Eof);
            if reader_tx.send(ev).is_err() || eof {
                break;
            }
        }
    });

    let mut running: Option<Running> = None;
    let mut draining: Vec<DrainingEntry> = Vec::new();
    let mut next_seq: u64 = 0;
    let mut queue: VecDeque<Pending> = VecDeque::new();
    let mut eof = false;
    let mut write = |line: String| -> bool {
        writeln!(out, "{line}").and_then(|_| out.flush()).map_err(|e| {
            eprintln!("rewind-mcp write error: {e}");
        }).is_ok()
    };

    loop {
        let now = Instant::now();
        draining.retain(|d| d.until > now);

        if running.is_none() {
            if draining.is_empty() {
                if let Some(next) = queue.pop_front() {
                    next_seq = next_seq.wrapping_add(1);
                    running = Some(start_with(next_seq, next, &tx, &exec));
                } else if eof {
                    break;
                }
            } else if eof {
                break;
            }
        }
        let next_wake = next_dispatcher_wake(running.as_ref(), &draining, &queue);
        let event = if let Some(wake) = next_wake {
            match rx.recv_timeout(wake.saturating_duration_since(Instant::now())) {
                Ok(ev) => Some(ev),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv() {
                Ok(ev) => Some(ev),
                Err(_) => break,
            }
        };
        let ok = match event {
            None => {
                let now = Instant::now();
                if let Some(r) = running.as_mut() {
                    // Deadline reached, or a stopped call did not unwind in time.
                    let stopping = r.stopping;
                    match stopping {
                        None => {
                            stop(r, Stop::Timeout, grace);
                            true
                        }
                        Some((why, _)) => {
                            let r = running.take().unwrap();
                            if !drain_window.is_zero() {
                                if let Some(until) = now.checked_add(drain_window) {
                                    draining.push(DrainingEntry { seq: r.seq, until });
                                }
                            }
                            write(protocol::stopped_response(r.id, why.kind(), r.timeout_s))
                        }
                    }
                } else {
                    draining.retain(|d| d.until > now);
                    let mut ok = true;
                    while let Some(pos) = queue.iter().position(|p| {
                        deadline_after(p.enqueued_at, p.timeout_s).is_some_and(|d| d <= now)
                    }) {
                        let p = queue.remove(pos).unwrap();
                        if !write(protocol::stopped_response(p.id, "timeout", p.timeout_s)) {
                            ok = false;
                            break;
                        }
                    }
                    ok
                }
            }
            Some(Event::Line(line)) => match protocol::classify(&line) {
                Incoming::Respond(resp) => write(resp),
                Incoming::Nothing => true,
                Incoming::Cancel(rid) => {
                    if let Some(r) = running.as_mut().filter(|r| r.id == rid) {
                        stop(r, Stop::Cancelled, grace);
                        true
                    } else if let Some(pos) = queue.iter().position(|p| p.id == rid) {
                        let p = queue.remove(pos).unwrap();
                        write(protocol::stopped_response(p.id, "cancelled", p.timeout_s))
                    } else {
                        true
                    }
                }
                Incoming::Call { id, name, args, timeout_s } => {
                    queue.push_back(Pending {
                        id,
                        name,
                        args,
                        timeout_s,
                        enqueued_at: Instant::now(),
                    });
                    true
                }
            },
            Some(Event::TooLong(len)) => write(protocol::too_large_response(len, cap)),
            Some(Event::Eof) => {
                eof = true;
                queue.clear();
                if let Some(r) = running.as_mut() {
                    stop(r, Stop::Cancelled, grace);
                }
                true
            }
            Some(Event::Done(seq, _id, resp)) => {
                // Only complete `running` when the worker generation matches; otherwise a late
                // worker evicted after `drain_window` could hijack a newer call with the same ID.
                if running.as_ref().is_some_and(|r| r.seq == seq) {
                    running = None;
                    write(resp)
                } else {
                    if let Some(pos) = draining.iter().position(|d| d.seq == seq) {
                        draining.remove(pos);
                    }
                    true
                }
            }
        };
        if !ok {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::sync::Mutex;

    struct ChannelReader {
        rx: mpsc::Receiver<Vec<u8>>,
        buf: Vec<u8>,
        pos: usize,
    }

    impl ChannelReader {
        fn new(rx: mpsc::Receiver<Vec<u8>>) -> Self {
            Self { rx, buf: Vec::new(), pos: 0 }
        }
    }

    impl Read for ChannelReader {
        fn read(&mut self, dst: &mut [u8]) -> std::io::Result<usize> {
            while self.pos >= self.buf.len() {
                match self.rx.recv() {
                    Ok(chunk) => {
                        self.buf = chunk;
                        self.pos = 0;
                    }
                    Err(_) => return Ok(0),
                }
            }
            let n = (self.buf.len() - self.pos).min(dst.len());
            dst[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    struct LineWriter {
        tx: Sender<String>,
        buf: Vec<u8>,
    }

    impl LineWriter {
        fn new(tx: Sender<String>) -> Self {
            Self { tx, buf: Vec::new() }
        }
    }

    impl Write for LineWriter {
        fn write(&mut self, src: &[u8]) -> std::io::Result<usize> {
            self.buf.extend_from_slice(src);
            while let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
                let line = String::from_utf8_lossy(&self.buf[..pos]).into_owned();
                self.buf.drain(..=pos);
                let _ = self.tx.send(line);
            }
            Ok(src.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn bounded_reader_discards_over_long_lines_and_keeps_the_next() {
        let big = "x".repeat(50);
        let data = format!("short\n{big}\nnext\ntail");
        let mut r = Cursor::new(data.into_bytes());
        assert_eq!(read_line_bounded(&mut r, 10).unwrap(), Some(Ok("short\n".into())));
        assert_eq!(read_line_bounded(&mut r, 10).unwrap(), Some(Err(51)));
        assert_eq!(read_line_bounded(&mut r, 10).unwrap(), Some(Ok("next\n".into())));
        assert_eq!(read_line_bounded(&mut r, 10).unwrap(), Some(Ok("tail".into())));
        assert_eq!(read_line_bounded(&mut r, 10).unwrap(), None);
    }

    #[test]
    fn serve_answers_requests_in_order_and_exits_after_input_ends() {
        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"rewind_where\",\"arguments\":{\"run_id\":\"abcd\",\"stepp\":1}}}\n",
        );
        let mut out = Vec::new();
        serve(Cursor::new(input.as_bytes().to_vec()), &mut out);
        let lines: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["id"], 1);
        assert_eq!(lines[1]["error"]["code"], -32602);
    }

    #[test]
    fn serve_eof_cancels_running_call_and_drops_queued_calls() {
        let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>();
        let (out_tx, out_rx) = mpsc::channel::<String>();
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let started_ids: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let call1_stopped: Arc<Mutex<Option<Stop>>> = Arc::new(Mutex::new(None));

        let started_ids_w = Arc::clone(&started_ids);
        let call1_stopped_w = Arc::clone(&call1_stopped);
        let srv = std::thread::spawn(move || {
            serve_with(
                ChannelReader::new(in_rx),
                LineWriter::new(out_tx),
                move |id, _name, _args, token| {
                    started_ids_w.lock().unwrap().push(id.clone());
                    if id == 1 {
                        let _ = started_tx.send(());
                        let until = Instant::now() + Duration::from_secs(5);
                        while token.stopped().is_none() && Instant::now() < until {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        *call1_stopped_w.lock().unwrap() = token.stopped();
                        protocol::stopped_response(id, "cancelled", 10)
                    } else {
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {"content": [], "isError": false}
                        })
                        .to_string()
                    }
                },
            );
        });

        in_tx
            .send(
                b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"rewind_where\",\"arguments\":{\"run_id\":\"aaaa0001\"}}}\n"
                    .to_vec(),
            )
            .unwrap();
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("call 1 did not start");

        in_tx
            .send(
                concat!(
                    "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"rewind_where\",\"arguments\":{\"run_id\":\"aaaa0002\"}}}\n",
                    "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"ping\"}\n",
                )
                .as_bytes()
                .to_vec(),
            )
            .unwrap();
        let ping_line = out_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("ping response missing");
        let ping_resp: Value = serde_json::from_str(&ping_line).unwrap();
        assert_eq!(ping_resp["id"], 3);

        // Closing stdin sends EOF while call 1 is running and call 2 is queued.
        drop(in_tx);
        srv.join().unwrap();

        assert_eq!(*call1_stopped.lock().unwrap(), Some(Stop::Cancelled));
        assert_eq!(*started_ids.lock().unwrap(), vec![serde_json::json!(1)]);
    }

    #[test]
    fn serve_waits_for_draining_abandoned_worker_before_starting_next_call() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>();
        let (out_tx, out_rx) = mpsc::channel::<String>();
        let (call1_started_tx, call1_started_rx) = mpsc::channel::<()>();
        let (call2_started_tx, call2_started_rx) = mpsc::channel::<()>();
        let (gate_tx, gate_rx) = mpsc::channel::<()>();
        let gate_rx = Arc::new(Mutex::new(gate_rx));
        let active_workers = Arc::new(AtomicUsize::new(0));
        let max_active_workers = Arc::new(AtomicUsize::new(0));

        let active_w = Arc::clone(&active_workers);
        let max_active_w = Arc::clone(&max_active_workers);
        let srv = std::thread::spawn(move || {
            serve_with_grace(
                ChannelReader::new(in_rx),
                LineWriter::new(out_tx),
                Duration::from_millis(30),
                move |id, _name, _args, _token| {
                    let prev = active_w.fetch_add(1, Ordering::SeqCst);
                    let cur = prev + 1;
                    max_active_w.fetch_max(cur, Ordering::SeqCst);
                    if id == 1 {
                        let _ = call1_started_tx.send(());
                        let _ = gate_rx.lock().unwrap().recv();
                    } else {
                        let _ = call2_started_tx.send(());
                    }
                    active_w.fetch_sub(1, Ordering::SeqCst);
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {"content": [], "isError": false}
                    })
                    .to_string()
                },
            );
        });

        in_tx
            .send(
                b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"rewind_where\",\"arguments\":{\"run_id\":\"aaaa0001\"}}}\n"
                    .to_vec(),
            )
            .unwrap();
        call1_started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("call 1 did not start");

        // Queue call 2, then cancel call 1 while call 1 ignores its token until gated.
        in_tx
            .send(
                concat!(
                    "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"rewind_where\",\"arguments\":{\"run_id\":\"aaaa0002\"}}}\n",
                    "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":1}}\n",
                )
                .as_bytes()
                .to_vec(),
            )
            .unwrap();

        // After stop_grace expires, call 1 gets an abandoned/cancelled response.
        let line1 = out_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("stopped response for call 1 missing");
        let resp1: Value = serde_json::from_str(&line1).unwrap();
        assert_eq!(resp1["id"], 1);
        assert_eq!(resp1["result"]["isError"], true);

        // Call 2 must NOT start while call 1 is still draining.
        assert!(
            call2_started_rx
                .recv_timeout(Duration::from_millis(60))
                .is_err(),
            "call 2 started while call 1 was still draining"
        );
        assert_eq!(max_active_workers.load(Ordering::SeqCst), 1);

        // Release call 1's gate: call 2 now starts and completes cleanly.
        gate_tx.send(()).unwrap();
        call2_started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("call 2 did not start after call 1 drained");
        let line2 = out_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("response for call 2 missing");
        let resp2: Value = serde_json::from_str(&line2).unwrap();
        assert_eq!(resp2["id"], 2);
        assert_eq!(resp2["result"]["isError"], false);

        drop(in_tx);
        srv.join().unwrap();
        assert_eq!(max_active_workers.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn serve_releases_drain_guard_if_worker_panics() {
        let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>();
        let (out_tx, out_rx) = mpsc::channel::<String>();
        let (call1_started_tx, call1_started_rx) = mpsc::channel::<()>();
        let (gate_tx, gate_rx) = mpsc::channel::<()>();
        let gate_rx = Arc::new(Mutex::new(gate_rx));

        let srv = std::thread::spawn(move || {
            serve_with_grace(
                ChannelReader::new(in_rx),
                LineWriter::new(out_tx),
                Duration::from_millis(30),
                move |id, _name, _args, _token| {
                    if id == 1 {
                        let _ = call1_started_tx.send(());
                        let _ = gate_rx.lock().unwrap().recv();
                        panic!("simulated worker panic");
                    }
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {"content": [], "isError": false}
                    })
                    .to_string()
                },
            );
        });

        in_tx
            .send(
                b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"rewind_where\",\"arguments\":{\"run_id\":\"aaaa0001\"}}}\n"
                    .to_vec(),
            )
            .unwrap();
        call1_started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("call 1 did not start");

        // Queue call 2 and cancel call 1 so call 1 moves into draining_ids after grace expires.
        in_tx
            .send(
                concat!(
                    "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"rewind_where\",\"arguments\":{\"run_id\":\"aaaa0002\"}}}\n",
                    "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":1}}\n",
                )
                .as_bytes()
                .to_vec(),
            )
            .unwrap();

        let line1 = out_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("stopped response for call 1 missing");
        let resp1: Value = serde_json::from_str(&line1).unwrap();
        assert_eq!(resp1["id"], 1);
        assert_eq!(resp1["result"]["isError"], true);

        // Unblock call 1 so it panics while draining; DoneOnDrop must release draining_ids.
        gate_tx.send(()).unwrap();
        let line2 = out_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("call 2 did not complete after panicked worker");
        let resp2: Value = serde_json::from_str(&line2).unwrap();
        assert_eq!(resp2["id"], 2);
        assert_eq!(resp2["result"]["isError"], false);

        drop(in_tx);
        srv.join().unwrap();
    }

    #[test]
    fn serve_evicts_wedged_abandoned_worker_after_drain_grace_and_ignores_stale_done() {
        let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>();
        let (out_tx, out_rx) = mpsc::channel::<String>();
        let (call1_started_tx, call1_started_rx) = mpsc::channel::<()>();
        let (call3_started_tx, call3_started_rx) = mpsc::channel::<()>();
        let (release1_tx, release1_rx) = mpsc::channel::<()>();
        let (release3_tx, release3_rx) = mpsc::channel::<()>();
        let release1_rx = Arc::new(Mutex::new(release1_rx));
        let release3_rx = Arc::new(Mutex::new(release3_rx));
        let call1_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let call1_once_w = Arc::clone(&call1_once);

        let srv = std::thread::spawn(move || {
            serve_with_graces(
                ChannelReader::new(in_rx),
                LineWriter::new(out_tx),
                Duration::from_millis(20),
                Duration::from_millis(60),
                move |id, _name, args, _token| {
                    let run_id = args["run_id"].as_str().unwrap_or("");
                    if run_id == "aaaa0001" && !call1_once_w.swap(true, std::sync::atomic::Ordering::SeqCst) {
                        let _ = call1_started_tx.send(());
                        // Simulate a permanently hung worker until test explicitly releases it at the end.
                        let _ = release1_rx.lock().unwrap().recv();
                        return serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {"content": [{"type": "text", "text": "stale1"}], "isError": false}
                        })
                        .to_string();
                    }
                    if run_id == "aaaa0003" {
                        let _ = call3_started_tx.send(());
                        let _ = release3_rx.lock().unwrap().recv();
                        return serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {"content": [{"type": "text", "text": "fresh3"}], "isError": false}
                        })
                        .to_string();
                    }
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {"content": [{"type": "text", "text": run_id}], "isError": false}
                    })
                    .to_string()
                },
            );
        });

        // 1. Start call 1 (id=1), queue call 2 (id=2), cancel call 1 -> call 1 abandons into drain.
        in_tx
            .send(
                b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"rewind_where\",\"arguments\":{\"run_id\":\"aaaa0001\"}}}\n"
                    .to_vec(),
            )
            .unwrap();
        call1_started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("call 1 did not start");

        in_tx
            .send(
                concat!(
                    "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"rewind_where\",\"arguments\":{\"run_id\":\"aaaa0002\"}}}\n",
                    "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":1}}\n",
                )
                .as_bytes()
                .to_vec(),
            )
            .unwrap();

        let line1 = out_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("stopped response for call 1 missing");
        let resp1: Value = serde_json::from_str(&line1).unwrap();
        assert_eq!(resp1["id"], 1);
        assert_eq!(resp1["result"]["isError"], true);

        // Call 1 never returns Event::Done; after bounded drain_window (60ms), call 2 MUST start and succeed!
        let line2 = out_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("call 2 remained permanently blocked by wedged call 1 in draining");
        let resp2: Value = serde_json::from_str(&line2).unwrap();
        assert_eq!(resp2["id"], 2);
        assert_eq!(resp2["result"]["isError"], false);
        assert_eq!(resp2["result"]["content"][0]["text"], "aaaa0002");

        // 2. Reuse the exact JSON-RPC id=1 for call 3 while wedged call 1 is STILL running;
        // when call 1 finally finishes late, its stale Done MUST NOT complete/hijack call 3!
        in_tx
            .send(
                b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"rewind_where\",\"arguments\":{\"run_id\":\"aaaa0003\"}}}\n"
                    .to_vec(),
            )
            .unwrap();
        call3_started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("call 3 did not start");

        release1_tx.send(()).unwrap();
        assert!(
            out_rx.recv_timeout(Duration::from_millis(80)).is_err(),
            "stale late Event::Done from wedged call 1 hijacked active call 3 with the same id"
        );

        release3_tx.send(()).unwrap();
        let line3 = out_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("call 3 response missing");
        let resp3: Value = serde_json::from_str(&line3).unwrap();
        assert_eq!(resp3["id"], 1);
        assert_eq!(resp3["result"]["isError"], false);
        assert_eq!(resp3["result"]["content"][0]["text"], "fresh3");

        drop(in_tx);
        srv.join().unwrap();
    }

    #[test]
    fn f08_checked_deadline_math_never_panics_on_huge_u64_timeout() {
        let now = Instant::now();
        assert_eq!(deadline_after(now, u64::MAX), None);

        let (tx, _rx) = mpsc::channel::<Event>();
        let exec = Arc::new(|_id: Value, _name: String, _args: Value, _tok: CancelToken| {
            String::new()
        });
        let pending_huge = Pending {
            id: serde_json::json!(1),
            name: "rewind_ls".to_string(),
            args: serde_json::json!({}),
            timeout_s: u64::MAX,
            enqueued_at: now,
        };
        let running = start_with(1, pending_huge, &tx, &exec);
        assert_eq!(running.deadline, None);
        let mut queue = VecDeque::new();
        queue.push_back(Pending {
            id: serde_json::json!(2),
            name: "rewind_ls".to_string(),
            args: serde_json::json!({}),
            timeout_s: u64::MAX,
            enqueued_at: now,
        });
        let draining = vec![DrainingEntry {
            seq: 99,
            until: now + Duration::from_secs(1),
        }];
        assert_eq!(next_dispatcher_wake(Some(&running), &[], &queue), None);
        assert_eq!(
            next_dispatcher_wake(None, &draining, &queue),
            Some(draining[0].until)
        );

        // End-to-end JSON-RPC call with huge timeout_s returns InvalidParams instead of panicking.
        let huge_req = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":10,\"method\":\"tools/call\",\"params\":{{\"name\":\"rewind_ls\",\"arguments\":{{\"timeout_s\":{}}}}}}}\n",
            u64::MAX
        );
        let mut out = Vec::new();
        serve(Cursor::new(huge_req.into_bytes()), &mut out);
        let resp: Value =
            serde_json::from_str(String::from_utf8(out).unwrap().trim()).unwrap();
        assert_eq!(resp["id"], 10);
        assert_eq!(resp["error"]["code"], -32602);
    }
}
