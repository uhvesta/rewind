use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, ChildStdout, Command, Stdio};
use tempfile::tempdir;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn ensure_sibling_rewindpy(mcp_bin: &Path) -> PathBuf {
    let exe_dir = mcp_bin.parent().unwrap();
    let bin_name = if cfg!(windows) {
        "rewindpy.exe"
    } else {
        "rewindpy"
    };
    let sibling = exe_dir.join(bin_name);
    if sibling.is_file() {
        return sibling;
    }

    let status = Command::new("cargo")
        .current_dir(workspace_root())
        .args(["build", "--bin", "rewindpy"])
        .status()
        .expect("failed to build rewindpy binary for integration test");
    assert!(status.success(), "cargo build --bin rewindpy failed");
    assert!(
        sibling.is_file(),
        "expected rewindpy binary at {}",
        sibling.display()
    );
    sibling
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
    let mcp_bin = PathBuf::from(env!("CARGO_BIN_EXE_rewind-mcp"));
    let _rewindpy = ensure_sibling_rewindpy(&mcp_bin);

    let root = workspace_root();
    let py_example = root.join("examples/py-uv-project");
    assert!(py_example.is_dir());

    let mut child = Command::new(&mcp_bin)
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
    assert_eq!(tools.len(), 8);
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
    ] {
        assert!(
            tool_names.contains(&expected),
            "missing tool {expected} in {tool_names:?}"
        );
    }

    // 4. tools/call(rewind_check) into a temporary store dir so we never depend on stale
    // untracked artifacts in examples/py-uv-project.
    let tmp_store = tempdir().unwrap();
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
