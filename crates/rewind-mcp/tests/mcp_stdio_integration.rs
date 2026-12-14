use rewind_core::events::{compute_event_hash, serialize_events};
use rewind_core::schedule::{DecisionKind, Schedule, ScheduleStep};
use rewind_core::schema::{
    CanonicalEvent, EventKind, FailureInfo, LocationInfo, PerturbationConfig, RunRecord, RunStatus,
    RuntimeKind, StrategyKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
};
use rewind_core::store::RunStore;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, ChildStdout, Command, Stdio};
use tempfile::tempdir;

fn absolutize_path(p: PathBuf) -> PathBuf {
    if p.is_absolute() {
        p
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(&p))
            .unwrap_or(p)
    }
}

fn resolve_bin(env_keys: &[&str], compile_default: Option<&str>) -> PathBuf {
    let raw = env_keys
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|s| !s.trim().is_empty()))
        .or_else(|| compile_default.map(str::to_string))
        .unwrap_or_else(|| panic!("none of {env_keys:?} set"));
    let p = absolutize_path(PathBuf::from(raw));
    // Keep sibling layout intact if `p` is already a file; canonicalize only if needed.
    if p.is_file() {
        std::fs::canonicalize(&p).unwrap_or(p)
    } else {
        p
    }
}

fn mcp_bin() -> PathBuf {
    resolve_bin(
        &["CARGO_BIN_EXE_rewind-mcp", "CARGO_BIN_EXE_rewind_mcp"],
        option_env!("CARGO_BIN_EXE_rewind-mcp"),
    )
}

fn hermetic_test_python() -> Option<PathBuf> {
    std::env::var("REWIND_TEST_PYTHON")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(|raw| absolutize_path(PathBuf::from(raw)))
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn ensure_sibling_rewindpy(mcp_bin: &Path) -> PathBuf {
    ensure_sibling_bin(mcp_bin, "rewindpy")
}

fn ensure_sibling_rewind(mcp_bin: &Path) -> PathBuf {
    ensure_sibling_bin(mcp_bin, "rewind")
}

fn send_rpc(stdin: &mut ChildStdin, stdout: &mut BufReader<ChildStdout>, req: Value) -> Value {
    let line = serde_json::to_string(&req).unwrap();
    writeln!(stdin, "{line}").unwrap();
    stdin.flush().unwrap();

    let mut resp_line = String::new();
    let n = stdout.read_line(&mut resp_line).unwrap();
    assert!(n > 0, "unexpected EOF from rewind-mcp stdout");
    serde_json::from_str(resp_line.trim()).expect("stdout line must be valid JSON-RPC")
}

fn send_notification(stdin: &mut ChildStdin, notif: Value) {
    let line = serde_json::to_string(&notif).unwrap();
    writeln!(stdin, "{line}").unwrap();
    stdin.flush().unwrap();
}

fn parse_tool_json(resp: &Value) -> Value {
    assert!(
        resp.get("error").is_none(),
        "unexpected JSON-RPC error: {resp}"
    );
    let result = &resp["result"];
    assert_eq!(
        result["isError"],
        json!(false),
        "tool returned isError=true: {result}"
    );
    let text = result["content"][0]["text"]
        .as_str()
        .expect("tool content[0].text must be string");
    assert!(
        !text.contains('\n'),
        "tool text payload should be compact JSON without newlines: {text}"
    );
    serde_json::from_str(text).expect("tool text must be valid JSON")
}

#[test]
fn mcp_stdio_end_to_end_py_uv_project() {
    let mcp_bin = mcp_bin();
    let rewindpy = ensure_sibling_rewindpy(&mcp_bin);

    let py_example_tmp = tempdir().unwrap();
    let hermetic_py = hermetic_test_python();
    let example_proj = workspace_root().join("examples/py-uv-project");
    let (py_example, maybe_venv) =
        if hermetic_py.is_some() || !example_proj.join(".venv/bin/python").is_file() {
            let proj = py_example_tmp.path().join("py-uv-project");
            std::fs::create_dir_all(proj.join("tests")).unwrap();
            std::fs::write(
                proj.join("pyproject.toml"),
                "[project]\nname = \"py-uv-project\"\nversion = \"0.1.0\"\n",
            )
            .unwrap();
            std::fs::write(
                proj.join("tests/test_counter.py"),
                r#""""Counter example: lost-update race vs Lock-synchronized fix."""

from __future__ import annotations

import threading


def test_counter_buggy() -> None:
    state = {"count": 0}

    def worker() -> None:
        for _ in range(15):
            current = state["count"]
            state["count"] = current + 1

    t1 = threading.Thread(target=worker)
    t2 = threading.Thread(target=worker)
    t1.start()
    t2.start()
    t1.join()
    t2.join()

    assert state["count"] == 30, f"Lost update: expected 30, got {state['count']}"


def test_counter_fixed() -> None:
    state = {"count": 0}
    lock = threading.Lock()

    def worker() -> None:
        for _ in range(15):
            with lock:
                current = state["count"]
                state["count"] = current + 1

    t1 = threading.Thread(target=worker)
    t2 = threading.Thread(target=worker)
    t1.start()
    t2.start()
    t1.join()
    t2.join()

    assert state["count"] == 30
"#,
            )
            .unwrap();
            (proj, hermetic_py)
        } else {
            (example_proj, None)
        };
    assert!(py_example.is_dir());

    let mcp_bin_abs = std::fs::canonicalize(&mcp_bin).unwrap_or_else(|_| mcp_bin.clone());
    let mut cmd = Command::new(&mcp_bin_abs);
    if workspace_root().is_dir() {
        cmd.current_dir(workspace_root());
    }
    cmd.env("REWIND_PY_BIN", &rewindpy);
    if let Some(ref py) = maybe_venv {
        cmd.env("REWIND_VENV", py);
        cmd.env("REWIND_FORK_SERVER", "0");
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn rewind-mcp");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    // 1. initialize (2025-03-26)
    let init_resp = send_rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "integration-test", "version": "0.1.0" }
            }
        }),
    );
    assert_eq!(init_resp["id"], 1);
    assert_eq!(init_resp["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "rewind-mcp");
    assert!(init_resp["result"]["capabilities"]["tools"].is_object());

    // 2. notifications/initialized (must produce NO response; verified by ping id=2 next)
    send_notification(
        &mut stdin,
        json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }),
    );
    let ping_resp = send_rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "ping"
        }),
    );
    assert_eq!(ping_resp["id"], 2);
    assert_eq!(ping_resp["result"], json!({}));

    // 3. tools/list
    let list_resp = send_rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/list"
        }),
    );
    let tools = list_resp["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 24);
    let tool_names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    for expected in [
        "rewind_check",
        "rewind_replay",
        "rewind_fork",
        "rewind_events",
        "rewind_where",
        "rewind_ls",
        "rewind_gradle_check_build",
        "rewind_gradle_diagnose",
        "rewind_prove",
        "rewind_why_no_repro",
        "rewind_repro",
        "rewind_why_failed",
        "rewind_audit_classpath",
        "rewind_verify_cache",
        "rewind_verify_inputs",
        "rewind_triage",
        "rewind_bisect_order",
        "rewind_unleash",
        "rewind_audit_bytecode",
        "rewind_slice_crash",
        "rewind_verify_config_cache",
        "rewind_verify_ic",
        "rewind_import_failure",
        "rewind_classify_diff",
    ] {
        assert!(
            tool_names.contains(&expected),
            "missing tool {expected} in {tool_names:?}"
        );
    }

    // 4. tools/call(rewind_check) into a temporary store dir inside working_dir so we never
    // depend on stale untracked artifacts while honoring workspace confinement.
    let tmp_store = tempfile::tempdir_in(&py_example).unwrap();
    let tmp_store_str = tmp_store.path().to_string_lossy().into_owned();
    let check_resp = send_rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "rewind_check",
                "arguments": {
                    "runtime": "python",
                    "target": "tests/test_counter.py::test_counter_buggy",
                    "working_dir": py_example.to_string_lossy(),
                    "seeds": 50,
                    "store": tmp_store_str
                }
            }
        }),
    );
    let check_json = parse_tool_json(&check_resp);
    assert_eq!(check_json["totalSchedules"], 50);
    assert!(
        check_json["failed"].as_u64().unwrap() > 0,
        "expected test_counter_buggy to fail on at least one seed: {check_json}"
    );
    assert!(check_json["firstFailure"].is_object());
    assert!(
        check_json["decidingStep"].is_u64() || check_json["decidingRange"].is_array(),
        "expected decidingStep or decidingRange in {check_json}"
    );
    assert!(check_json["firstDivergence"].is_object());

    let new_fail_id = check_json["firstFailure"]["runId"]
        .as_str()
        .unwrap()
        .to_string();
    let target_step = check_json["decidingStep"]
        .as_u64()
        .or_else(|| check_json["firstFailure"]["failure"]["step"].as_u64())
        .expect("expected decidingStep or firstFailure.failure.step");

    // 5. tools/call(rewind_ls) against tmp_store verifying new_fail_id is listed
    let ls_resp = send_rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "rewind_ls",
                "arguments": {
                    "store": tmp_store_str,
                    "status": "fail",
                    "limit": 100
                }
            }
        }),
    );
    let ls_json = parse_tool_json(&ls_resp);
    let runs = ls_json["runs"].as_array().unwrap();
    assert!(
        runs.iter()
            .any(|r| r["runId"].as_str() == Some(new_fail_id.as_str())),
        "expected {new_fail_id} in rewind_ls output: {ls_json}"
    );

    // 6. tools/call(rewind_where) on the newly recorded failing run at target_step
    let where_resp = send_rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "rewind_where",
                "arguments": {
                    "store": tmp_store_str,
                    "run_id": new_fail_id,
                    "step": target_step,
                    "context_window": 3
                }
            }
        }),
    );
    let where_json = parse_tool_json(&where_resp);
    assert_eq!(where_json["step"], target_step);
    assert!(where_json["active_thread"].is_string());
    assert!(where_json["threads"]["T0"].is_object());
    assert!(where_json["event_at_step"].is_object());
    let surrounding = where_json["surrounding_events"].as_array().unwrap();
    assert!(!surrounding.is_empty());
    let win_lo = target_step.saturating_sub(3);
    let win_hi = target_step + 3;
    assert!(surrounding
        .iter()
        .all(|e| {
            let s = e["step"].as_u64().unwrap();
            s >= win_lo && s <= win_hi
        }));

    // 7. tools/call(rewind_events) on the same run around target_step
    let events_resp = send_rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "rewind_events",
                "arguments": {
                    "store": tmp_store_str,
                    "run_id": new_fail_id,
                    "from": target_step.saturating_sub(5),
                    "to": target_step + 5,
                    "limit": 10
                }
            }
        }),
    );
    let events_json = parse_tool_json(&events_resp);
    assert!(events_json["returned"].as_u64().unwrap() >= 1);

    // 8. Verify rewind_replay and rewind_fork on the newly discovered failing run
    let replay_resp = send_rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {
                "name": "rewind_replay",
                "arguments": {
                    "run_id": new_fail_id,
                    "working_dir": py_example.to_string_lossy(),
                    "store": tmp_store_str
                }
            }
        }),
    );
    let replay_json = parse_tool_json(&replay_resp);
    assert_eq!(replay_json["identical"], true);

    let fork_step = check_json["passingForkStep"].as_u64().unwrap_or(1);
    let fork_resp = send_rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {
                "name": "rewind_fork",
                "arguments": {
                    "runtime": "auto",
                    "run_id": new_fail_id,
                    "step": fork_step,
                    "seed": 99,
                    "working_dir": py_example.to_string_lossy(),
                    "store": tmp_store_str
                }
            }
        }),
    );
    let fork_json = parse_tool_json(&fork_resp);
    assert_eq!(fork_json["parentRunId"], new_fail_id);
    assert_eq!(fork_json["forkFromStep"], fork_step);

    // 9. tools/call(rewind_why_no_repro) using an existing or seeded passing run in tmp_store
    let pass_ls_resp = send_rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "rewind_ls",
                "arguments": {
                    "store": tmp_store_str,
                    "status": "pass",
                    "limit": 1
                }
            }
        }),
    );
    let pass_ls_json = parse_tool_json(&pass_ls_resp);
    let pass_run_id = if let Some(existing_id) = pass_ls_json["runs"]
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|r| r["runId"].as_str())
    {
        existing_id.to_string()
    } else {
        let store = RunStore::new(tmp_store.path().to_path_buf());
        let seeded_id = "pass_why_01";
        let (_id, pass_dir) = store.allocate_run_dir(seeded_id).unwrap();
        let evs = vec![CanonicalEvent {
            step: 0,
            t: 0,
            tid: "T0".to_string(),
            kind: EventKind::RunStart,
            op: "start".to_string(),
            loc: String::new(),
            res: String::new(),
            detail: "seed=0".to_string(),
        }];
        let ev_bytes = serialize_events(&evs).unwrap();
        std::fs::write(pass_dir.join("events.jsonl"), &ev_bytes).unwrap();
        let rec = RunRecord {
            format_version: 1,
            run_id: seeded_id.to_string(),
            runtime: RuntimeKind::Python,
            runtime_version: "3.12.0".to_string(),
            target: "tests/test_counter.py::test_counter_buggy".to_string(),
            command: vec!["python3".to_string()],
            inputs_hash: "sha256:00".to_string(),
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 30_000_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status: RunStatus::Pass,
            exit_code: 0,
            steps: 1,
            virtual_time_ns: 1000,
            event_count: evs.len() as u64,
            event_hash: compute_event_hash(&ev_bytes),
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
            target_name: Some("test_counter_buggy".to_string()),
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
        store.write_run_record(&pass_dir, &rec).unwrap();
        seeded_id.to_string()
    };

    let why_resp = send_rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "rewind_why_no_repro",
                "arguments": {
                    "store": tmp_store_str,
                    "run_id": pass_run_id
                }
            }
        }),
    );
    let why_json = parse_tool_json(&why_resp);
    assert!(why_json["targetExecuted"].is_object(), "{why_json}");
    assert!(why_json["threads"].is_object(), "{why_json}");
    assert!(why_json["callbacks"].is_object(), "{why_json}");
    assert!(why_json["externalBoundaries"].is_object(), "{why_json}");
    assert!(why_json["clock"].is_object(), "{why_json}");
    assert!(why_json["environment"].is_object(), "{why_json}");
    assert!(why_json["scheduleDiversity"].is_object(), "{why_json}");
    assert_eq!(
        why_json["diagnostics"].as_array().unwrap().len(),
        7,
        "{why_json}"
    );
    assert!(why_json["nextCommands"].is_array(), "{why_json}");

    // Close stdin and ensure clean exit with zero stderr noise
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "rewind-mcp exited with status {}: stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "unexpected stderr from rewind-mcp: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
#[test]
fn mcp_stdio_rewind_prove_and_build_verify_e2e() {
    use std::os::unix::fs::PermissionsExt;

    let mcp_bin = mcp_bin();
    let rewind_bin = ensure_sibling_rewind(&mcp_bin);

    // 1. Setup temporary Gradle project with mock ./gradlew
    let gradle_proj = tempdir().unwrap();
    let gradlew = gradle_proj.path().join("gradlew");
    let gradle_fixed_flag = gradle_proj.path().join("fixed.flag");
    std::fs::write(
        &gradlew,
        format!(
            r#"#!/bin/sh
order=""
for arg in "$@"; do
  case "$arg" in
    -Prewind.taskOrder=*) order="${{arg#-Prewind.taskOrder=}}" ;;
  esac
done
if [ -f "{flag}" ]; then
  exit 0
fi
case "$order" in
  *":produce"*":consume"*) exit 0 ;;
  *":consume"*":produce"*) echo "missing shared output" >&2; exit 1 ;;
esac
exit 0
"#,
            flag = gradle_fixed_flag.display()
        ),
    )
    .unwrap();
    let mut perms = std::fs::metadata(&gradlew).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&gradlew, perms).unwrap();

    // 2. Setup temporary Python project + store + mock_py.sh for runtime causal proof
    let rt_proj = tempdir().unwrap();
    std::fs::write(
        rt_proj.path().join("pyproject.toml"),
        "[project]\nname = \"prove-e2e\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let rt_fixed_flag = rt_proj.path().join("fixed.flag");
    let mock_py = rt_proj.path().join("mock_py.sh");
    let py_interp = hermetic_test_python()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "python3".to_string());
    std::fs::write(
        &mock_py,
        format!(
            r#"#!/bin/sh
if [ "$1" = "-c" ]; then
  echo "3.12.0"
  echo "1"
  exit 0
fi
exec "{py_interp}" -c '
import json, os

with open(os.environ["REWIND_CONFIG"]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
mode = cfg["mode"]
forced_step = cfg.get("forcedStep")
forced_tid = cfg.get("forcedTid")
fixed = os.path.exists({flag_json})

def emit(events):
    with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
        for ev in events:
            out.write(json.dumps(ev, separators=(",", ":")) + "\n")

def write_sched(tids):
    data = bytearray(b"RWND")
    data += (1).to_bytes(2, "little")
    data += (0).to_bytes(2, "little")
    data += int(cfg["seed"]).to_bytes(8, "little")
    for tid in tids:
        data.append(tid & 0x7F)
        data.append(0)
    with open(os.path.join(run_dir, "schedule.bin"), "wb") as f:
        f.write(data)

if mode == "replay":
    with open(cfg["parentEventsPath"], "r") as pf:
        lines = [json.loads(line) for line in pf if line.strip()]
    has_fail = any(ev.get("detail") == "wrong" for ev in lines)
    if fixed and has_fail:
        lines[-1]["detail"] = "fixed_now"
        emit(lines)
        res = {{"status": "pass", "exitCode": 0, "steps": len(lines) - 1, "virtualTimeNs": 4000, "failure": None}}
    else:
        emit(lines)
        status = "fail" if has_fail else "pass"
        res = {{
            "status": status,
            "exitCode": 0 if status == "pass" else 1,
            "steps": len(lines) - 1,
            "virtualTimeNs": 4000,
            "failure": None if status == "pass" else {{"kind": "assertion", "message": "race lost", "step": 4,
                                                        "location": {{"file": "race.py", "line": 12, "function": None}}}},
        }}
else:
    chose_t1 = (forced_step == 3 and forced_tid == 1)
    passed = True if fixed else chose_t1
    events = [
        {{"step": 0, "t": 0, "tid": "T0", "kind": "RUN_START", "op": "start", "loc": "", "res": "", "detail": "seed=7"}},
        {{"step": 1, "t": 1000, "tid": "T0", "kind": "THREAD_CREATE", "op": "thread.start", "loc": "race.py:5", "res": "T1", "detail": ""}},
        {{"step": 2, "t": 2000, "tid": "T0", "kind": "STEP", "op": "prep", "loc": "race.py:8", "res": "", "detail": ""}},
    ]
    if chose_t1:
        events.append({{"step": 3, "t": 3000, "tid": "T1", "kind": "MEM_WRITE", "op": "write", "loc": "race.py:21", "res": "shared_x", "detail": "ok"}})
        events.append({{"step": 4, "t": 4000, "tid": "T0", "kind": "MEM_READ", "op": "read", "loc": "race.py:12", "res": "shared_x", "detail": "ok"}})
        write_sched([0, 0, 1, 0])
    else:
        detail = "ok" if fixed else "wrong"
        events.append({{"step": 3, "t": 3000, "tid": "T0", "kind": "MEM_READ", "op": "read", "loc": "race.py:12", "res": "shared_x", "detail": detail}})
        events.append({{"step": 4, "t": 4000, "tid": "T1", "kind": "MEM_WRITE", "op": "write", "loc": "race.py:21", "res": "shared_x", "detail": detail}})
        write_sched([0, 0, 0, 1])
    emit(events)
    res = {{
        "status": "pass" if passed else "fail",
        "exitCode": 0 if passed else 1,
        "steps": 4,
        "virtualTimeNs": 4000,
        "failure": None if passed else {{"kind": "assertion", "message": "race lost", "step": 4,
                                         "location": {{"file": "race.py", "line": 12, "function": None}}}},
    }}
    # Like a real worker: a complete decision manifest when requested or on failure
    # (decision 3: T0 and T1 enabled; schedule record index 2 is the thread chosen there).
    if cfg.get("recordBranchPoints") or not passed:
        bp = {{"step": 3, "chosenTid": 1 if chose_t1 else 0, "alternatives": [0 if chose_t1 else 1],
              "loc": "race.py:8", "op": "prep"}}
        with open(os.path.join(run_dir, "branch_points.json"), "w") as out:
            json.dump({{"schemaVersion": "rewind-branch-points/v1", "runId": cfg.get("runId"),
                       "totalBranchPoints": 1, "truncated": False, "branchPoints": [bp]}}, out)

with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump(res, out)
'
"#,
            py_interp = py_interp,
            flag_json = serde_json::to_string(&rt_fixed_flag.to_string_lossy().into_owned()).unwrap()
        ),
    )
    .unwrap();
    let mut py_perms = std::fs::metadata(&mock_py).unwrap().permissions();
    py_perms.set_mode(0o755);
    std::fs::set_permissions(&mock_py, py_perms).unwrap();

    let rt_store_dir = rt_proj.path().join(".rewind-rt/runs");
    let store = RunStore::new(rt_store_dir.clone());
    let fail_id = "beef1234";
    let (_id, fail_dir) = store.allocate_run_dir(fail_id).unwrap();
    let evs = vec![
        CanonicalEvent {
            step: 0,
            t: 0,
            tid: "T0".to_string(),
            kind: EventKind::RunStart,
            op: "start".to_string(),
            loc: String::new(),
            res: String::new(),
            detail: "seed=7".to_string(),
        },
        CanonicalEvent {
            step: 1,
            t: 1000,
            tid: "T0".to_string(),
            kind: EventKind::ThreadCreate,
            op: "thread.start".to_string(),
            loc: "race.py:5".to_string(),
            res: "T1".to_string(),
            detail: String::new(),
        },
        CanonicalEvent {
            step: 2,
            t: 2000,
            tid: "T0".to_string(),
            kind: EventKind::Step,
            op: "prep".to_string(),
            loc: "race.py:8".to_string(),
            res: String::new(),
            detail: String::new(),
        },
        CanonicalEvent {
            step: 3,
            t: 3000,
            tid: "T0".to_string(),
            kind: EventKind::MemRead,
            op: "read".to_string(),
            loc: "race.py:12".to_string(),
            res: "shared_x".to_string(),
            detail: "wrong".to_string(),
        },
        CanonicalEvent {
            step: 4,
            t: 4000,
            tid: "T1".to_string(),
            kind: EventKind::MemWrite,
            op: "write".to_string(),
            loc: "race.py:21".to_string(),
            res: "shared_x".to_string(),
            detail: "wrong".to_string(),
        },
    ];
    let ev_bytes = serialize_events(&evs).unwrap();
    std::fs::write(fail_dir.join("events.jsonl"), &ev_bytes).unwrap();
    let ev_hash = compute_event_hash(&ev_bytes);
    let sched = Schedule::new(
        7,
        vec![
            ScheduleStep {
                thread_id: 0,
                kind: DecisionKind::Run,
                clock_advance_ns: None,
            },
            ScheduleStep {
                thread_id: 0,
                kind: DecisionKind::Run,
                clock_advance_ns: None,
            },
            ScheduleStep {
                thread_id: 0,
                kind: DecisionKind::Run,
                clock_advance_ns: None,
            },
            ScheduleStep {
                thread_id: 1,
                kind: DecisionKind::Run,
                clock_advance_ns: None,
            },
        ],
    );
    sched.write_to_file(&fail_dir.join("schedule.bin")).unwrap();

    let rec = RunRecord {
        format_version: 1,
        run_id: fail_id.to_string(),
        runtime: RuntimeKind::Python,
        runtime_version: "3.12.0".to_string(),
        target: "race.py::test_race".to_string(),
        command: vec![mock_py.to_string_lossy().into_owned()],
        inputs_hash: "sha256:00".to_string(),
        strategy: StrategyKind::Pct,
        seed: 7,
        depth: 3,
        max_steps: 1000,
        timeout_virtual_ns: 30_000_000_000,
        parent_run_id: None,
        fork_from_step: None,
        status: RunStatus::Fail,
        exit_code: 1,
        steps: 4,
        virtual_time_ns: 4000,
        event_count: evs.len() as u64,
        event_hash: ev_hash,
        failure: Some(FailureInfo {
            kind: "assertion".to_string(),
            message: "race lost".to_string(),
            step: Some(4),
            thread: Some("T0".to_string()),
            location: Some(LocationInfo {
                file: "race.py".to_string(),
                line: Some(12),
                function: None,
            }),
            deadlock: None,
            divergence: None,
        }),
        started_at_utc: "2026-12-10T00:00:00Z".to_string(),
        duration_ms: 5,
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
    store.write_run_record(&fail_dir, &rec).unwrap();

    // 3. Spawn rewind-mcp and run JSON-RPC initialize -> tools/list -> tools/call(rewind_prove)
    let mut child = Command::new(&mcp_bin)
        .env("REWIND_BIN", &rewind_bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn rewind-mcp");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let init_resp = send_rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "prove-e2e-test", "version": "0.1.0" }
            }
        }),
    );
    assert_eq!(init_resp["result"]["protocolVersion"], "2025-03-26");

    send_notification(
        &mut stdin,
        json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }),
    );

    let list_resp = send_rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list"
        }),
    );
    let tools = list_resp["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 24);
    assert!(tools.iter().any(|t| t["name"] == "rewind_prove"));
    assert!(tools.iter().any(|t| t["name"] == "rewind_why_no_repro"));
    assert!(tools.iter().any(|t| t["name"] == "rewind_repro"));

    // 4. Build proof via MCP stdio -> PROVEN_BUILD_CAUSAL, then fix & verify -> FIXED
    let gradle_wd = gradle_proj.path().to_string_lossy().into_owned();
    let build_prove_resp = send_rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "rewind_prove",
                "arguments": {
                    "mode": "build",
                    "working_dir": gradle_wd,
                    "tasks": [":produce", ":consume"],
                    "passing_order": [":produce", ":consume"],
                    "failing_order": [":consume", ":produce"],
                    "out": "build-proof.json"
                }
            }
        }),
    );
    let build_proof = parse_tool_json(&build_prove_resp);
    assert_eq!(build_proof["verdict"], "PROVEN_BUILD_CAUSAL");
    assert_eq!(build_proof["minimalDiffSize"], 1);
    assert_eq!(
        build_proof["buildEvidence"]["swappedPair"],
        json!([":produce", ":consume"])
    );

    std::fs::write(&gradle_fixed_flag, "fixed\n").unwrap();
    let build_verify_resp = send_rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "rewind_prove",
                "arguments": {
                    "mode": "build",
                    "working_dir": gradle_wd,
                    "verify": "build-proof.json"
                }
            }
        }),
    );
    let build_verified = parse_tool_json(&build_verify_resp);
    assert_eq!(build_verified["verdict"], "FIXED");

    // 5. Runtime schedule proof via MCP stdio -> PROVEN_CAUSAL, then fix & verify -> FIXED
    let rt_wd = rt_proj.path().to_string_lossy().into_owned();
    let rt_store_str = rt_store_dir.to_string_lossy().into_owned();
    let mock_py_str = mock_py.to_string_lossy().into_owned();
    let rt_prove_resp = send_rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "rewind_prove",
                "arguments": {
                    "run_id": fail_id,
                    "mode": "schedule",
                    "runtime": "python",
                    "python": mock_py_str,
                    "working_dir": rt_wd,
                    "store": rt_store_str,
                    "out": "rt-proof.json"
                }
            }
        }),
    );
    let rt_proof = parse_tool_json(&rt_prove_resp);
    assert_eq!(rt_proof["verdict"], "PROVEN_CAUSAL");
    assert_eq!(rt_proof["minimalDiffSize"], 1);
    assert_eq!(rt_proof["pivot"]["step"], 3);

    std::fs::write(&rt_fixed_flag, "fixed\n").unwrap();
    let rt_verify_resp = send_rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "rewind_prove",
                "arguments": {
                    "verify": "rt-proof.json",
                    "runtime": "python",
                    "python": mock_py_str,
                    "working_dir": rt_wd,
                    "store": rt_store_str
                }
            }
        }),
    );
    let rt_verified = parse_tool_json(&rt_verify_resp);
    assert_eq!(rt_verified["verdict"], "FIXED");

    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "rewind-mcp exited with status {}: stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "unexpected stderr from rewind-mcp: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn mcp_stdio_wave3_import_failure_and_classify_diff_roundtrip() {
    let mcp_bin = mcp_bin();
    let rewind_bin = ensure_sibling_rewind(&mcp_bin);
    let work = tempdir().unwrap();
    let work_str = work.path().to_string_lossy().into_owned();

    let mut child = Command::new(&mcp_bin)
        .env("REWIND_BIN", &rewind_bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn rewind-mcp");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let init_resp = send_rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "wave3-stdio-test", "version": "0.1.0" }
            }
        }),
    );
    assert_eq!(init_resp["result"]["protocolVersion"], "2025-03-26");

    send_notification(
        &mut stdin,
        json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }),
    );

    let list_resp = send_rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list"
        }),
    );
    let tools = list_resp["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 24);
    for expected in [
        "rewind_unleash",
        "rewind_audit_bytecode",
        "rewind_slice_crash",
        "rewind_verify_config_cache",
        "rewind_verify_ic",
        "rewind_import_failure",
        "rewind_classify_diff",
    ] {
        assert!(
            tools.iter().any(|t| t["name"] == expected),
            "missing wave3 tool {expected}"
        );
    }

    let java_trace = "java.lang.NullPointerException: Cannot invoke \"String.length()\" because \"s\" is null\n\tat com.example.App.run(App.java:42)\n\tat com.example.AppTest.testRun(AppTest.java:10)";
    let import_resp = send_rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "rewind_import_failure",
                "arguments": {
                    "working_dir": work_str,
                    "log": java_trace
                }
            }
        }),
    );
    let import_json = parse_tool_json(&import_resp);
    assert_eq!(import_json["count"], 1, "{import_json}");
    assert_eq!(
        import_json["imported"].as_array().map(|a| a.len()),
        Some(1),
        "{import_json}"
    );
    assert_eq!(
        import_json["imported"][0]["detectedFormat"],
        "java_stack_trace",
        "{import_json}"
    );

    let diff_text = "\
diff --git a/src/main/java/com/example/App.java b/src/main/java/com/example/App.java\n\
--- a/src/main/java/com/example/App.java\n\
+++ b/src/main/java/com/example/App.java\n\
@@ -40,3 +40,4 @@ public class App {\n\
     public void run(String s) {\n\
+        System.out.println(s.length());\n\
     }\n\
 }\n";
    let classify_resp = send_rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "rewind_classify_diff",
                "arguments": {
                    "working_dir": work_str,
                    "diff_text": diff_text,
                    "test_id": "com.example.AppTest#testRun",
                    "stack_frame": ["com.example.App.run(App.java:41)"]
                }
            }
        }),
    );
    let classify_json = parse_tool_json(&classify_resp);
    assert!(classify_json["diffSummary"]["files"].is_array(), "{classify_json}");
    assert_eq!(
        classify_json["verdicts"][0]["testId"],
        "com.example.AppTest#testRun",
        "{classify_json}"
    );
    assert!(
        classify_json["verdicts"][0]["classification"].is_string(),
        "{classify_json}"
    );

    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "rewind-mcp exited with status {}: stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "unexpected stderr from rewind-mcp: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn ensure_sibling_bin(mcp_bin: &Path, name: &str) -> PathBuf {
    let env_key = format!("CARGO_BIN_EXE_{name}");
    if let Some(raw) = std::env::var(&env_key)
        .ok()
        .filter(|s| !s.trim().is_empty())
    {
        let p = absolutize_path(PathBuf::from(raw));
        if p.is_file() {
            return std::fs::canonicalize(&p).unwrap_or(p);
        }
    }

    let file = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    let sibling = mcp_bin.parent().unwrap().join(file);
    if sibling.is_file() {
        return sibling;
    }

    let status = Command::new("cargo")
        .current_dir(workspace_root())
        .args(["build", "--bin", name])
        .status()
        .unwrap_or_else(|e| panic!("failed to build {name} binary for integration test: {e}"));
    assert!(status.success(), "cargo build --bin {name} failed");
    assert!(
        sibling.is_file(),
        "expected {name} binary at {}",
        sibling.display()
    );
    sibling
}

/// A stdio session with rewind-mcp (initialize + initialized already sent).
struct McpSession {
    child: std::process::Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl McpSession {
    fn start(envs: &[(&str, &Path)], cwd: Option<&Path>) -> Self {
        let mut cmd = Command::new(mcp_bin());
        for (k, v) in envs {
            cmd.env(k, v);
        }
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rewind-mcp");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut s = McpSession { child, stdin, stdout, next_id: 1 };
        let init = s.request("initialize", json!({"protocolVersion": "2025-03-26",
            "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}}));
        assert!(init.get("result").is_some(), "{init}");
        send_notification(&mut s.stdin, json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        s
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        let resp = send_rpc(
            &mut self.stdin,
            &mut self.stdout,
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
        );
        assert_eq!(resp["id"], id, "{resp}");
        resp
    }

    fn call(&mut self, tool: &str, args: Value) -> Value {
        self.request("tools/call", json!({"name": tool, "arguments": args}))
    }

    /// Send a raw line without waiting for a response.
    fn send_line(&mut self, line: &str) {
        writeln!(self.stdin, "{line}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn recv(&mut self) -> Value {
        let mut line = String::new();
        assert!(self.stdout.read_line(&mut line).unwrap() > 0, "EOF from rewind-mcp");
        serde_json::from_str(line.trim()).unwrap()
    }
}

/// Parse the structured `isError` body of a tool result.
fn tool_error_body(resp: &Value) -> Value {
    assert_eq!(resp["result"]["isError"], true, "{resp}");
    serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

#[cfg(unix)]
fn pid_alive(pid: i32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .map_or(false, |s| s.success())
}

/// Mock `rewind` that records the pid of a grandchild in its own process
/// group (like rewind's worker JVMs), then waits on it; or, with FAIL set,
/// prints a large stderr and exits 3.
#[cfg(unix)]
fn write_slow_mock(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join("rewind");
    std::fs::write(
        &p,
        "#!/bin/sh\nif [ -n \"$FAIL\" ]; then i=0; while [ $i -lt 300 ]; do echo \"stderr line $i ........................\" >&2; i=$((i+1)); done; echo 'not json'; exit 3; fi\nperl -e 'setpgrp(0,0); exec \"sleep\", \"60\"' & echo $! > \"$PIDFILE.tmp\"; mv \"$PIDFILE.tmp\" \"$PIDFILE\"; wait\n",
    )
    .unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

#[cfg(unix)]
fn wait_for_pid(pidfile: &Path) -> i32 {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        if let Ok(s) = std::fs::read_to_string(pidfile) {
            if let Ok(pid) = s.trim().parse() {
                return pid;
            }
        }
        assert!(std::time::Instant::now() < until, "mock never started");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[cfg(unix)]
fn wait_dead(pid: i32) {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while pid_alive(pid) && std::time::Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(!pid_alive(pid), "grandchild {pid} survived");
}

/// While a tool call runs the server answers `ping`; `notifications/cancelled`
/// kills the call's whole process tree (including a grandchild in another
/// process group) and the call gets a structured `cancelled` error (A6:M06).
#[cfg(unix)]
#[test]
fn mcp_stdio_ping_during_call_and_cancel_kills_process_tree() {
    let tmp = tempdir().unwrap();
    let mock = write_slow_mock(tmp.path());
    let pidfile = tmp.path().join("pid");
    let mut s = McpSession::start(
        &[("REWIND_BIN", mock.as_path()), ("PIDFILE", pidfile.as_path()),
          ("REWIND_MCP_KILL_GRACE_MS", Path::new("200"))],
        None,
    );
    s.send_line(&json!({"jsonrpc": "2.0", "id": 50, "method": "tools/call",
        "params": {"name": "rewind_why_failed", "arguments": {}}}).to_string());
    let grandchild = wait_for_pid(&pidfile);
    let ping = s.request("ping", json!({}));
    assert_eq!(ping["result"], json!({}), "{ping}");
    let list = s.request("tools/list", json!({}));
    assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 24);

    s.send_line(&json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
        "params": {"requestId": 50, "reason": "user"}}).to_string());
    let resp = s.recv();
    assert_eq!(resp["id"], 50, "{resp}");
    let body = tool_error_body(&resp);
    assert_eq!(body["error"]["kind"], "cancelled", "{body}");
    assert!(body["error"]["command"][1] == "why-failed", "{body}");
    wait_dead(grandchild);

    // The server keeps serving afterwards.
    let ping = s.request("ping", json!({}));
    assert_eq!(ping["result"], json!({}));
}

/// `timeout_s` bounds a call: the tree is killed and a `timeout` error returned.
#[cfg(unix)]
#[test]
fn mcp_stdio_timeout_s_kills_the_call_and_reports_timeout() {
    let tmp = tempdir().unwrap();
    let mock = write_slow_mock(tmp.path());
    let pidfile = tmp.path().join("pid");
    let mut s = McpSession::start(
        &[("REWIND_BIN", mock.as_path()), ("PIDFILE", pidfile.as_path()),
          ("REWIND_MCP_KILL_GRACE_MS", Path::new("200"))],
        None,
    );
    // Long enough for the mock to start its grandchild on a loaded machine.
    s.send_line(&json!({"jsonrpc": "2.0", "id": 60, "method": "tools/call",
        "params": {"name": "rewind_why_failed", "arguments": {"timeout_s": 5}}}).to_string());
    let grandchild = wait_for_pid(&pidfile);
    let resp = s.recv();
    assert_eq!(resp["id"], 60, "{resp}");
    let body = tool_error_body(&resp);
    assert_eq!(body["error"]["kind"], "timeout", "{body}");
    assert!(body["next"][0].as_str().unwrap().contains("timeout_s"), "{body}");
    wait_dead(grandchild);
}

/// A failing CLI yields a structured `cli_exit` body with bounded tails.
#[cfg(unix)]
#[test]
fn mcp_stdio_cli_failure_is_structured_and_bounded() {
    let tmp = tempdir().unwrap();
    let mock = write_slow_mock(tmp.path());
    let mut s = McpSession::start(
        &[("REWIND_BIN", mock.as_path()), ("FAIL", Path::new("1"))],
        None,
    );
    let resp = s.call("rewind_why_failed", json!({}));
    let body = tool_error_body(&resp);
    let e = &body["error"];
    assert_eq!(e["kind"], "cli_exit", "{body}");
    assert_eq!(e["exitCode"], 3, "{body}");
    assert_eq!(e["stderrTruncated"], true, "{body}");
    assert!(e["stderrTail"].as_str().unwrap().len() <= 4096);
    assert!(e["stderrTail"].as_str().unwrap().contains("stderr line 299"));
    assert_eq!(e["stdoutTail"], "not json\n");
    assert_eq!(e["command"][1], "why-failed");
}

/// An over-long request line gets a JSON-RPC error and the server goes on.
#[test]
fn mcp_stdio_rejects_oversized_request_lines() {
    let mut s = McpSession::start(&[("REWIND_MCP_MAX_REQUEST_BYTES", Path::new("1024"))], None);
    let big = "x".repeat(4000);
    s.send_line(&json!({"jsonrpc": "2.0", "id": 9, "method": "ping", "params": {"pad": big}}).to_string());
    let resp = s.recv();
    assert_eq!(resp["error"]["code"], -32600, "{resp}");
    assert!(resp["error"]["message"].as_str().unwrap().contains("1024-byte limit"));
    let ping = s.request("ping", json!({}));
    assert_eq!(ping["result"], json!({}));
}

impl Drop for McpSession {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn minimal_record(run_id: &str, runtime: RuntimeKind) -> RunRecord {
    RunRecord {
        format_version: 1,
        run_id: run_id.to_string(),
        runtime,
        runtime_version: "17".to_string(),
        target: "pkg.FooTest#bar".to_string(),
        command: Vec::new(),
        inputs_hash: "sha256:00".to_string(),
        strategy: StrategyKind::Pct,
        seed: 0,
        depth: 3,
        max_steps: 1000,
        timeout_virtual_ns: 30_000_000_000,
        parent_run_id: None,
        fork_from_step: None,
        status: RunStatus::Fail,
        exit_code: 1,
        steps: 4,
        virtual_time_ns: 0,
        event_count: 0,
        event_hash: "sha256:00".to_string(),
        failure: None,
        started_at_utc: "2026-12-10T00:00:00Z".to_string(),
        duration_ms: 5,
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
    }
}

/// Option-definition flags of `<bin> <sub> --help` (only lines that define an
/// option, so flags merely mentioned in prose do not count).
fn help_flags(bin: &Path, sub: &str) -> std::collections::BTreeSet<String> {
    let out = Command::new(bin).args([sub, "--help"]).output().unwrap();
    assert!(out.status.success(), "{} {sub} --help failed", bin.display());
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let t = l.trim_start();
            let t = if t.starts_with('-') && t.get(2..4) == Some(", ") { &t[4..] } else { t };
            t.strip_prefix("--")
                .map(|rest| format!("--{}", rest.split([' ', '=', '<']).next().unwrap()))
        })
        .collect()
}

/// A value that satisfies a published property schema.
fn synth_value(schema: &Value) -> Value {
    if let Some(e) = schema["enum"].as_array() {
        return e.last().unwrap().clone();
    }
    if schema.get("oneOf").is_some() {
        return json!(["x"]);
    }
    match schema["type"].as_str() {
        Some("string") => json!("x"),
        Some("boolean") => json!(true),
        Some("array") => json!(["x"]),
        Some("integer") => {
            let min = schema["minimum"].as_u64().unwrap_or(0).max(1);
            json!(schema["maximum"].as_u64().map_or(min, |max| min.min(max)))
        }
        Some("object") => json!({}),
        other => panic!("unsupported schema type {other:?}: {schema}"),
    }
}

/// Every option the server forwards for any published property must exist in
/// the real CLI's `--help`, and every published property must be forwarded
/// (unless the server consumes it itself). Mock `rewind`, `rewindjvm`,
/// `rewindpy` record argv; the real binaries supply `--help`.
#[cfg(unix)]
#[test]
fn mcp_stdio_every_forwarded_option_exists_in_cli_help() {
    use std::os::unix::fs::PermissionsExt;

    let mcp_bin = mcp_bin();
    let real: Vec<(&str, PathBuf)> = ["rewind", "rewindjvm", "rewindpy"]
        .into_iter()
        .map(|n| (n, ensure_sibling_bin(&mcp_bin, n)))
        .collect();

    let tmp = tempdir().unwrap();
    let mock_dir = tmp.path().join("mock");
    std::fs::create_dir_all(&mock_dir).unwrap();
    let log = tmp.path().join("argv.log");
    let mut envs: Vec<(&str, PathBuf)> = vec![("MOCK_LOG", log.clone())];
    for (name, env_key) in [
        ("rewind", "REWIND_BIN"),
        ("rewindjvm", "REWIND_JVM_BIN"),
        ("rewindpy", "REWIND_PY_BIN"),
    ] {
        let p = mock_dir.join(name);
        std::fs::write(&p, "#!/bin/sh\n{ basename \"$0\"; for a in \"$@\"; do printf '%s\\n' \"$a\"; done; } > \"$MOCK_LOG\"\necho '{}'\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        envs.push((env_key, p));
    }
    let store_dir = tmp.path().join("store");
    let store = RunStore::new(store_dir.clone());
    for (id, rt) in [("abcd1111", RuntimeKind::Jvm), ("abcd2222", RuntimeKind::Python)] {
        let (_, dir) = store.allocate_run_dir(id).unwrap();
        store.write_run_record(&dir, &minimal_record(id, rt)).unwrap();
    }
    let env_refs: Vec<(&str, &Path)> = envs.iter().map(|(k, v)| (*k, v.as_path())).collect();
    let mut s = McpSession::start(&env_refs, None);
    let list = s.request("tools/list", json!({}));
    let tools = list["result"]["tools"].as_array().unwrap().clone();

    // Tools that never spawn the CLI (served in-process from rewind-core).
    let in_process = [
        "rewind_events",
        "rewind_where",
        "rewind_ls",
        "rewind_gradle_diagnose",
        "rewind_why_no_repro",
    ];
    // Properties the server consumes itself (cwd, deadline, positionals, build mode).
    let server_side = [
        "working_dir", "timeout_s", "target", "tests", "task", "tasks", "run_id", "capsule",
        "build",
    ];
    let wd = tmp.path().to_string_lossy().into_owned();
    let store_str = store_dir.to_string_lossy().into_owned();
    // (tool, overrides, removed properties, properties not forwarded in this route)
    let mut scenarios: Vec<(String, Value, Vec<&str>, Vec<&str>)> = vec![
        ("rewind_check".into(), json!({"runtime": "jvm"}),
            vec!["expected_signature", "signature_file", "preempt_on", "python", "venv", "runner"],
            vec!["runtime"]),
        ("rewind_check".into(), json!({"runtime": "python"}),
            vec![
                "expected_signature", "signature_file", "gradle_task", "gradle_args",
                "include_packages", "exclude_packages", "jvm_args", "cp", "junit",
                "agent_jar", "jdk_vendor", "jdk_version",
            ],
            vec!["runtime"]),
        ("rewind_check".into(), json!({"runtime": "jvm"}), vec![], vec!["python", "venv", "runner"]),
        ("rewind_check".into(), json!({"runtime": "python"}), vec![], vec![
            "cp", "junit", "gradle_args", "include_packages", "exclude_packages",
            "jvm_args", "agent_jar", "jdk_vendor", "jdk_version",
        ]),
        ("rewind_replay".into(), json!({"run_id": "abcd1111", "store": store_str}), vec![], vec!["runtime"]),
        ("rewind_replay".into(), json!({"run_id": "abcd2222", "store": store_str, "runtime": "python"}),
            vec![], vec!["runtime"]),
        ("rewind_fork".into(), json!({"run_id": "abcd1111", "store": store_str}), vec![], vec!["runtime"]),
        ("rewind_fork".into(), json!({"run_id": "abcd2222", "store": store_str, "runtime": "python"}),
            vec![], vec!["runtime"]),
        ("rewind_gradle_check_build".into(), json!({
            "no_init_script": false,
            "snapshot": {
                "mode": "turbo",
                "criu_vm": "x",
                "threshold_steps": 100,
                "jdk_vendor": "temurin",
                "jdk_version": 21
            }
        }), vec![], vec!["no_init_script", "snapshot"]),
        ("rewind_gradle_check_build".into(), json!({"no_init_script": true}),
            vec!["init_script"], vec!["snapshot"]),
        ("rewind_prove".into(), json!({"mode": "schedule", "build": false}), vec!["verify"],
            vec!["seeds", "gradle_args", "targeted", "passing_order", "failing_order", "task_order_seed", "output_files"]),
        ("rewind_prove".into(), json!({"mode": "schedule", "build": false}), vec![],
            vec!["seeds", "gradle_args", "mode", "targeted", "passing_order", "failing_order", "task_order_seed", "output_files"]),
        ("rewind_prove".into(), json!({"mode": "build", "build": true}), vec![
            "verify", "run_id", "mode", "runtime", "store", "cp", "junit", "python",
            "gradle_task", "preempt_on", "fault_spec", "queue_delay_max_ms", "jobs",
            "deciding_step", "unmanaged", "executor_descriptors", "no_warm_pool",
            "agent_jar", "jvm_args", "jdk_vendor", "jdk_version", "venv", "runner",
            "expected_signature", "signature_file",
        ], vec!["mode"]),
        ("rewind_repro".into(), json!({}), vec!["capsule"], vec![]),
        ("rewind_repro".into(), json!({"last": false}), vec!["project_dir"], vec![]),
    ];
    for t in &tools {
        let name = t["name"].as_str().unwrap();
        if !in_process.contains(&name) && !scenarios.iter().any(|s| s.0 == name) {
            scenarios.push((name.to_string(), json!({}), vec![], vec![]));
        }
    }

    let mut help_cache = std::collections::HashMap::new();
    for (tool, overrides, removed, route_server_side) in &scenarios {
        let def = tools.iter().find(|t| t["name"] == tool.as_str()).unwrap();
        let props = def["inputSchema"]["properties"].as_object().unwrap();
        let mut args = serde_json::Map::new();
        for (k, ps) in props {
            if !removed.contains(&k.as_str()) && k != "timeout_s" {
                args.insert(k.clone(), synth_value(ps));
            }
        }
        args.insert("working_dir".into(), json!(wd));
        for (k, v) in overrides.as_object().unwrap() {
            args.insert(k.clone(), v.clone());
        }
        let _ = std::fs::remove_file(&log);
        let resp = s.call(tool, Value::Object(args.clone()));
        assert!(resp.get("error").is_none(), "{tool}: {resp}");
        let argv: Vec<String> = std::fs::read_to_string(&log)
            .unwrap_or_else(|_| panic!("{tool} did not spawn the CLI: {resp}"))
            .lines()
            .map(str::to_string)
            .collect();
        let (bin_name, sub) = (argv[0].clone(), argv[1].clone());
        let bin = &real.iter().find(|(n, _)| *n == bin_name).unwrap().1;
        let flags = help_cache
            .entry((bin_name.clone(), sub.clone()))
            .or_insert_with(|| help_flags(bin, &sub));
        let emitted: Vec<String> = argv[2..]
            .iter()
            .take_while(|a| a.as_str() != "--")
            .filter(|a| a.starts_with("--"))
            .map(|a| a.split('=').next().unwrap().to_string())
            .collect();
        for flag in &emitted {
            assert!(
                flags.contains(flag),
                "{tool} forwards {flag} but `{bin_name} {sub} --help` has no such option"
            );
        }
        for (k, v) in &args {
            if server_side.contains(&k.as_str())
                || route_server_side.contains(&k.as_str())
                || v == &json!(false)
            {
                continue;
            }
            let kebab = k.replace('_', "-");
            let mut candidates = vec![format!("--{kebab}"), format!("--{}", kebab.trim_end_matches('s'))];
            match k.as_str() {
                "project_dir" => candidates.extend(["--dir".to_string(), "--project-dir".to_string()]),
                "classpath" => candidates.extend(["--cp".to_string(), "--classpath".to_string()]),
                "step" => candidates.push("--from".to_string()),
                _ => {}
            }
            assert!(
                candidates.iter().any(|c| emitted.contains(c)),
                "{tool}: published property '{k}' is not forwarded to `{bin_name} {sub}` (argv {argv:?})"
            );
        }
    }
}

#[test]
fn mcp_stdio_rejects_arguments_outside_the_schema_with_invalid_params() {
    let mut s = McpSession::start(&[], None);
    let resp = s.call("rewind_where", json!({"run_id": "abcd", "stepp": 3}));
    assert_eq!(resp["error"]["code"], -32602, "{resp}");
    let msg = resp["error"]["message"].as_str().unwrap();
    assert!(msg.contains("unknown argument 'stepp'"), "{msg}");
    assert!(msg.contains("did you mean 'step'"), "{msg}");
    assert!(msg.contains("valid arguments: context_window, run_id, step"), "{msg}");

    let resp = s.call("rewind_check", json!({"target": "A#b", "seeds": 0}));
    assert_eq!(resp["error"]["code"], -32602, "{resp}");
    let resp = s.call("rewind_check", json!({"target": "A#b", "seeds": 1, "snapshot_mode": "turbo"}));
    assert_eq!(resp["error"]["code"], -32602, "{resp}");

    let list = s.request("tools/list", json!({}));
    let tools = list["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 24);
    for t in tools {
        let props = t["inputSchema"]["properties"].as_object().unwrap();
        assert!(!props.contains_key("expectedSignature"), "{}", t["name"]);
        assert!(!props.contains_key("signatureFile"), "{}", t["name"]);
    }
}

/// A relative `working_dir` (and the store found under it) is resolved once
/// against the server's cwd: the child runs in `<cwd>/example` and receives an
/// absolute `--store`, instead of `example/.rewind-rt/runs` relative to a cwd
/// that is already `example` (A6:M09).
#[cfg(unix)]
#[test]
fn mcp_stdio_relative_working_dir_and_store_resolve_once() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let project = root.join("example");
    let store_dir = project.join(".rewind-rt/runs");
    let store = RunStore::new(store_dir.clone());
    let (_, run_dir) = store.allocate_run_dir("feedbeef01").unwrap();
    store
        .write_run_record(&run_dir, &minimal_record("feedbeef01", RuntimeKind::Jvm))
        .unwrap();
    let log = root.join("argv.log");
    let mock = root.join("rewindjvm");
    std::fs::write(
        &mock,
        "#!/bin/sh\n{ pwd -P; for a in \"$@\"; do printf '%s\\n' \"$a\"; done; } > \"$MOCK_LOG\"\necho '{\"identical\":true}'\n",
    )
    .unwrap();
    std::fs::set_permissions(&mock, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut s = McpSession::start(
        &[("REWIND_JVM_BIN", mock.as_path()), ("MOCK_LOG", log.as_path())],
        Some(&root),
    );
    let resp = s.call("rewind_replay", json!({"working_dir": "example", "run_id": "feedbeef01"}));
    let out = parse_tool_json(&resp);
    assert_eq!(out["identical"], true);
    let argv: Vec<String> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(argv[0], project.to_string_lossy(), "child cwd: {argv:?}");
    let i = argv.iter().position(|a| a == "--store").expect("--store");
    assert_eq!(argv[i + 1], store_dir.to_string_lossy(), "{argv:?}");

    // An explicit relative store resolves against working_dir, also once.
    let resp = s.call(
        "rewind_replay",
        json!({"working_dir": "example", "store": ".rewind-rt/runs", "run_id": "feedbeef01"}),
    );
    parse_tool_json(&resp);
    let argv = std::fs::read_to_string(&log).unwrap();
    assert!(argv.contains(&format!("--store\n{}\n", store_dir.display())), "{argv}");

    let resp = s.call("rewind_replay", json!({"working_dir": "nope", "run_id": "feedbeef01"}));
    assert_eq!(resp["error"]["code"], -32602, "{resp}");
    let msg = resp["error"]["message"].as_str().unwrap();
    assert!(msg.contains("working_dir 'nope'") && msg.contains("does not exist"), "{msg}");
}

/// RT-11: `rewind_gradle_check_build` and `rewind_prove(mode="build")` run via supervised `rewind`
/// subprocesses, so cancellation and `timeout_s` cleanly tree-kill `./gradlew` and its descendants.
#[cfg(unix)]
#[test]
fn mcp_stdio_cancel_and_timeout_kill_check_build_and_prove_build_trees() {
    use std::os::unix::fs::PermissionsExt;

    let mcp_bin = mcp_bin();
    let rewind_bin = ensure_sibling_rewind(&mcp_bin);
    let tmp = tempdir().unwrap();
    let pidfile = tmp.path().join("gradlew.pid");
    let gradlew = tmp.path().join("gradlew");
    std::fs::write(
        &gradlew,
        r#"#!/bin/sh
perl -e 'setpgrp(0,0); exec "sleep", "60"' &
echo $! > "$PIDFILE.tmp"
mv "$PIDFILE.tmp" "$PIDFILE"
wait
"#,
    )
    .unwrap();
    std::fs::set_permissions(&gradlew, std::fs::Permissions::from_mode(0o755)).unwrap();

    let wd = tmp.path().to_string_lossy().into_owned();
    let mut s = McpSession::start(
        &[
            ("REWIND_BIN", rewind_bin.as_path()),
            ("PIDFILE", pidfile.as_path()),
            ("REWIND_MCP_KILL_GRACE_MS", Path::new("200")),
        ],
        None,
    );

    // 1. Cancel `rewind_gradle_check_build` mid-run -> kills `./gradlew` grandchild tree.
    s.send_line(
        &json!({
            "jsonrpc": "2.0",
            "id": 71,
            "method": "tools/call",
            "params": {
                "name": "rewind_gradle_check_build",
                "arguments": {
                    "working_dir": wd,
                    "project_dir": ".",
                    "tasks": [":check"],
                    "seeds": 2
                }
            }
        })
        .to_string(),
    );
    let gpid1 = wait_for_pid(&pidfile);
    s.send_line(
        &json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": {"requestId": 71, "reason": "user"}
        })
        .to_string(),
    );
    let resp1 = s.recv();
    assert_eq!(resp1["id"], 71, "{resp1}");
    let body1 = tool_error_body(&resp1);
    assert_eq!(body1["error"]["kind"], "cancelled", "{body1}");
    assert_eq!(body1["error"]["command"][1], "check-build", "{body1}");
    wait_dead(gpid1);
    let _ = std::fs::remove_file(&pidfile);

    // 2. Timeout `rewind_prove` build mode -> kills `./gradlew` grandchild tree cleanly.
    s.send_line(
        &json!({
            "jsonrpc": "2.0",
            "id": 72,
            "method": "tools/call",
            "params": {
                "name": "rewind_prove",
                "arguments": {
                    "mode": "build",
                    "working_dir": wd,
                    "tasks": [":produce", ":consume"],
                    "passing_order": [":produce", ":consume"],
                    "failing_order": [":consume", ":produce"],
                    "timeout_s": 2
                }
            }
        })
        .to_string(),
    );
    let gpid2 = wait_for_pid(&pidfile);
    let resp2 = s.recv();
    assert_eq!(resp2["id"], 72, "{resp2}");
    let body2 = tool_error_body(&resp2);
    assert_eq!(body2["error"]["kind"], "timeout", "{body2}");
    assert_eq!(body2["error"]["command"][1], "prove-build", "{body2}");
    wait_dead(gpid2);

    // 3. Server remains responsive afterwards.
    let ping = s.request("ping", json!({}));
    assert_eq!(ping["result"], json!({}));
}
