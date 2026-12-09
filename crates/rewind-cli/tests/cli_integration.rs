use rewind_core::events::serialize_events;
use rewind_core::schema::{
    CanonicalEvent, EventKind, FailureInfo, RunRecord, RunStatus, RuntimeKind, StrategyKind,
    DEFAULT_LOCALE, DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
};
use rewind_core::store::RunStore;
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use tempfile::tempdir;

fn rewind_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rewind"))
}

#[test]
fn help_displays_four_step_workflow_and_subcommands() {
    let out = Command::new(rewind_bin())
        .arg("--help")
        .output()
        .expect("run rewind --help");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("diagnose"));
    assert!(stdout.contains("check"));
    assert!(stdout.contains("where"));
    assert!(stdout.contains("replay"));
    assert!(stdout.contains("fork"));
    assert!(stdout.contains("fork-sweep"));
    assert!(stdout.contains("jvm"));
    assert!(stdout.contains("py"));
    assert!(stdout.contains("bisect-order"));
    assert!(stdout.contains("diff-artifacts"));
    assert!(stdout.contains("install-skills"));
    assert!(stdout.contains("uninstall-plugin"));
    assert!(stdout.contains("install-gradle"));
}

#[test]
fn install_and_uninstall_skills_refuse_non_tty_with_exit_code_2() {
    let fake_home = tempdir().unwrap();

    for subcmd in ["install-skills", "install-plugin", "uninstall-plugin"] {
        let out = Command::new(rewind_bin())
            .arg(subcmd)
            .env("HOME", fake_home.path())
            .stdin(Stdio::null())
            .output()
            .expect("spawn rewind");
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit code 2 for `{subcmd}`, got {:?}, stderr={}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("rewind install-skills must be run interactively by a human in a terminal (refusing non-TTY / agent invocation)."),
            "unexpected stderr for `{subcmd}`: {stderr}"
        );
    }

    assert!(
        fs::read_dir(fake_home.path()).unwrap().next().is_none(),
        "expected nothing written to HOME when refused"
    );
}

#[test]
fn diagnose_emits_next_pointers_in_text_and_json() {
    let proj = tempdir().unwrap();
    let report_dir = proj.path().join("build/reports/rewind");
    fs::create_dir_all(&report_dir).unwrap();
    fs::write(
        report_dir.join("failure-report.json"),
        serde_json::to_string_pretty(&json!({
            "schemaVersion": "rewind-diagnose/v1",
            "status": "failed",
            "kind": "test_failure",
            "failedTasks": [":app:test", ":gen:buildArtifact"],
            "failedTests": [{
                "className": "com.example.RaceTest",
                "methodName": "flaky",
                "taskPath": ":app:test",
                "message": "expected 2 got 1"
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    let text_out = Command::new(rewind_bin())
        .args(["diagnose", "--dir"])
        .arg(proj.path())
        .output()
        .unwrap();
    assert!(text_out.status.success());
    let text = String::from_utf8_lossy(&text_out.stdout);
    assert!(text.contains("next: rewind check --runtime jvm --junit --seeds 50 -- com.example.RaceTest#flaky"));
    assert!(text.contains("next: rewind check-build --dir"));
    assert!(text.contains(":gen:buildArtifact"));

    let json_out = Command::new(rewind_bin())
        .args(["diagnose", "--json", "--dir"])
        .arg(proj.path())
        .output()
        .unwrap();
    assert!(json_out.status.success());
    let parsed: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    let next = parsed["next"].as_array().unwrap();
    assert_eq!(next.len(), 2);
    assert!(next[0]
        .as_str()
        .unwrap()
        .contains("com.example.RaceTest#flaky"));
    assert!(next[1]
        .as_str()
        .unwrap()
        .contains("rewind check-build"));
}

#[test]
fn ls_where_and_events_auto_resolve_gradle_store_and_emit_pointers() {
    let proj = tempdir().unwrap();
    let store_dir = proj.path().join(".rewind/runs");
    let store = RunStore::new(store_dir);
    let (run_id, run_dir) = store.allocate_run_dir("cafe1234").unwrap();

    let events = vec![
        CanonicalEvent {
            step: 0,
            t: 0,
            tid: "T0".to_string(),
            kind: EventKind::RunStart,
            op: "start".to_string(),
            loc: String::new(),
            res: String::new(),
            detail: String::new(),
        },
        CanonicalEvent {
            step: 1,
            t: 0,
            tid: "T1".to_string(),
            kind: EventKind::SyncAcquire,
            op: "lock.acquire".to_string(),
            loc: "App.java:10".to_string(),
            res: "lock:1".to_string(),
            detail: String::new(),
        },
        CanonicalEvent {
            step: 2,
            t: 0,
            tid: "T1".to_string(),
            kind: EventKind::SyncBlock,
            op: "lock.block".to_string(),
            loc: "App.java:11".to_string(),
            res: "lock:2".to_string(),
            detail: "owner=T2".to_string(),
        },
    ];

    let rec = RunRecord {
        format_version: 1,
        run_id: run_id.clone(),
        runtime: RuntimeKind::Jvm,
        runtime_version: "17".to_string(),
        target: "com.example.DeadlockTest#test".to_string(),
        command: vec!["java".to_string()],
        inputs_hash: "sha256:00".to_string(),
        strategy: StrategyKind::Pct,
        seed: 3,
        depth: 3,
        max_steps: 1000,
        timeout_virtual_ns: 30_000_000_000,
        parent_run_id: None,
        fork_from_step: None,
        status: RunStatus::Deadlock,
        exit_code: 1,
        steps: 2,
        virtual_time_ns: 0,
        event_count: events.len() as u64,
        event_hash: "sha256:11".to_string(),
        failure: Some(FailureInfo {
            kind: "deadlock".to_string(),
            message: "cycle".to_string(),
            step: Some(2),
            thread: Some("T1".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        }),
        started_at_utc: "2026-12-08T00:00:00Z".to_string(),
        duration_ms: 5,
        detect_external_io: false,
        fail_on_external_io: false,
        fault_inject: Vec::new(),
        granularity: "full".to_string(),
        virtual_cpus: DEFAULT_VIRTUAL_CPUS,
        timezone: DEFAULT_TIMEZONE.to_string(),
        locale: DEFAULT_LOCALE.to_string(),
        perturbations: Default::default(),
    };
    store.write_run_record(&run_dir, &rec).unwrap();
    fs::write(run_dir.join("events.jsonl"), serialize_events(&events).unwrap()).unwrap();

    // `rewind ls` discovers `.rewind/runs`
    let ls_out = Command::new(rewind_bin())
        .args(["ls", "--json"])
        .current_dir(proj.path())
        .output()
        .unwrap();
    assert!(ls_out.status.success());
    let ls_json: Value = serde_json::from_slice(&ls_out.stdout).unwrap();
    assert_eq!(ls_json["count"], 1);
    assert_eq!(ls_json["runs"][0]["runId"], "cafe1234");
    assert_eq!(ls_json["next"][0], "rewind where cafe1234 --step 2");

    // `rewind where` defaults to failure step 2 and prints next pointers
    let where_out = Command::new(rewind_bin())
        .args(["where", "cafe1234"])
        .current_dir(proj.path())
        .output()
        .unwrap();
    assert!(where_out.status.success());
    let where_txt = String::from_utf8_lossy(&where_out.stdout);
    assert!(where_txt.contains("holds=[lock:1] waiting_on=lock:2"));
    assert!(where_txt.contains("next: rewind events cafe1234 --from 0 --to 12"));
    assert!(where_txt.contains("next: rewind fork cafe1234 2"));

    // `rewind events --tid T1 --json` filters by tid and emits next pointer
    let ev_out = Command::new(rewind_bin())
        .args(["events", "cafe1234", "--tid", "T1", "--json"])
        .current_dir(proj.path())
        .output()
        .unwrap();
    assert!(ev_out.status.success());
    let ev_json: Value = serde_json::from_slice(&ev_out.stdout).unwrap();
    assert_eq!(ev_json["count"], 2);
    assert_eq!(ev_json["next"][0], "rewind where cafe1234 --step 2");
}

fn build_stored_zip(entries: &[(&str, &[u8], u16, u16)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();

    for &(name, data, dos_time, dos_date) in entries {
        let crc = rewind_core::artifact_diff::crc32_ieee(data);
        let lfh_offset = out.len() as u32;
        let nb = name.as_bytes();

        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&dos_time.to_le_bytes());
        out.extend_from_slice(&dos_date.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(nb);
        out.extend_from_slice(data);

        cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        cd.extend_from_slice(&0x031Eu16.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&dos_time.to_le_bytes());
        cd.extend_from_slice(&dos_date.to_le_bytes());
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&lfh_offset.to_le_bytes());
        cd.extend_from_slice(nb);
    }

    let cd_offset = out.len() as u32;
    let cd_size = cd.len() as u32;
    out.extend_from_slice(&cd);

    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

#[test]
fn diff_artifacts_cli_reports_identical_timestamp_order_and_content_diffs() {
    let dir = tempdir().unwrap();
    let jar_a = dir.path().join("a.jar");
    let jar_same = dir.path().join("same.jar");
    let jar_ts = dir.path().join("ts.jar");
    let jar_order = dir.path().join("order.jar");
    let jar_content = dir.path().join("content.jar");

    fs::write(
        &jar_a,
        build_stored_zip(&[
            ("a.txt", b"alpha", 0x0800, 0x5821),
            ("b.txt", b"beta", 0x0800, 0x5821),
        ]),
    )
    .unwrap();
    fs::write(
        &jar_same,
        build_stored_zip(&[
            ("a.txt", b"alpha", 0x0800, 0x5821),
            ("b.txt", b"beta", 0x0800, 0x5821),
        ]),
    )
    .unwrap();
    fs::write(
        &jar_ts,
        build_stored_zip(&[
            ("a.txt", b"alpha", 0x1000, 0x5821),
            ("b.txt", b"beta", 0x0800, 0x5821),
        ]),
    )
    .unwrap();
    fs::write(
        &jar_order,
        build_stored_zip(&[
            ("b.txt", b"beta", 0x0800, 0x5821),
            ("a.txt", b"alpha", 0x0800, 0x5821),
        ]),
    )
    .unwrap();
    fs::write(
        &jar_content,
        build_stored_zip(&[
            ("a.txt", b"alpha", 0x0800, 0x5821),
            ("b.txt", b"BETA-CHANGED", 0x0800, 0x5821),
        ]),
    )
    .unwrap();

    // Identical: exit 0
    let ident_txt = Command::new(rewind_bin())
        .arg("diff-artifacts")
        .arg(&jar_a)
        .arg(&jar_same)
        .output()
        .unwrap();
    assert_eq!(ident_txt.status.code(), Some(0));
    let txt = String::from_utf8_lossy(&ident_txt.stdout);
    assert!(txt.contains("kind=identical"));
    assert!(txt.contains("next: rewind ls"));

    let ident_json = Command::new(rewind_bin())
        .arg("diff-artifacts")
        .arg(&jar_a)
        .arg(&jar_same)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(ident_json.status.code(), Some(0));
    let parsed_ident: Value = serde_json::from_slice(&ident_json.stdout).unwrap();
    assert_eq!(parsed_ident["kind"], "identical");
    assert!(!parsed_ident["next"].as_array().unwrap().is_empty());

    // Timestamp-only: exit 1
    let ts_txt = Command::new(rewind_bin())
        .arg("diff-artifacts")
        .arg(&jar_a)
        .arg(&jar_ts)
        .output()
        .unwrap();
    assert_eq!(ts_txt.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&ts_txt.stdout).contains("kind=timestamp_only"));

    let ts_json = Command::new(rewind_bin())
        .arg("diff-artifacts")
        .arg(&jar_a)
        .arg(&jar_ts)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(ts_json.status.code(), Some(1));
    let parsed_ts: Value = serde_json::from_slice(&ts_json.stdout).unwrap();
    assert_eq!(parsed_ts["kind"], "timestamp_only");
    assert_eq!(parsed_ts["timestampChanged"], 1);
    assert!(!parsed_ts["next"].as_array().unwrap().is_empty());

    // Order-only: exit 1
    let order_json = Command::new(rewind_bin())
        .arg("diff-artifacts")
        .arg(&jar_a)
        .arg(&jar_order)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(order_json.status.code(), Some(1));
    let parsed_order: Value = serde_json::from_slice(&order_json.stdout).unwrap();
    assert_eq!(parsed_order["kind"], "order_only");
    assert_eq!(parsed_order["orderChanged"], 2);

    // Content-diff: exit 1
    let content_txt = Command::new(rewind_bin())
        .arg("diff-artifacts")
        .arg(&jar_a)
        .arg(&jar_content)
        .output()
        .unwrap();
    assert_eq!(content_txt.status.code(), Some(1));
    let content_s = String::from_utf8_lossy(&content_txt.stdout);
    assert!(content_s.contains("kind=content_diff"));
    assert!(content_s.contains("next: rewind check-build"));

    let content_json = Command::new(rewind_bin())
        .arg("diff-artifacts")
        .arg(&jar_a)
        .arg(&jar_content)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(content_json.status.code(), Some(1));
    let parsed_content: Value = serde_json::from_slice(&content_json.stdout).unwrap();
    assert_eq!(parsed_content["kind"], "content_diff");
    assert_eq!(parsed_content["contentChanged"], 1);
}

#[test]
fn bisect_order_help_succeeds() {
    let out = Command::new(rewind_bin())
        .args(["bisect-order", "--help"])
        .output()
        .expect("run rewind bisect-order --help");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("--victim"));
    assert!(stdout.contains("--test-order-seed"));
    assert!(stdout.contains("--max-runs"));
}

#[test]
fn fork_sweep_help_succeeds() {
    let out = Command::new(rewind_bin())
        .args(["fork-sweep", "--help"])
        .output()
        .expect("run rewind fork-sweep --help");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    for flag in [
        "--from",
        "--to",
        "--stride",
        "--seeds",
        "--seed",
        "--strategy",
        "--keep-going",
        "--jobs",
        "--store",
        "--json",
        "wakeup",
        "pct-sync",
    ] {
        assert!(stdout.contains(flag), "missing {flag} in help:\n{stdout}");
    }
}

#[cfg(unix)]
#[test]
fn fork_sweep_end_to_end_auto_resolves_store_and_emits_pointers() {
    use std::os::unix::fs::PermissionsExt;

    let proj = tempdir().unwrap();
    let store_dir = proj.path().join(".rewind-rt/runs");
    let store = RunStore::new(store_dir);
    let (run_id, run_dir) = store.allocate_run_dir("deadbeef").unwrap();

    let events = vec![
        CanonicalEvent {
            step: 0,
            t: 0,
            tid: "T0".to_string(),
            kind: EventKind::RunStart,
            op: "start".to_string(),
            loc: String::new(),
            res: String::new(),
            detail: String::new(),
        },
        CanonicalEvent {
            step: 1,
            t: 0,
            tid: "T0".to_string(),
            kind: EventKind::Step,
            op: "line".to_string(),
            loc: "app.py:1".to_string(),
            res: String::new(),
            detail: String::new(),
        },
        CanonicalEvent {
            step: 2,
            t: 0,
            tid: "T0".to_string(),
            kind: EventKind::Step,
            op: "line".to_string(),
            loc: "app.py:2".to_string(),
            res: String::new(),
            detail: String::new(),
        },
        CanonicalEvent {
            step: 3,
            t: 0,
            tid: "T0".to_string(),
            kind: EventKind::Step,
            op: "line".to_string(),
            loc: "app.py:3".to_string(),
            res: String::new(),
            detail: String::new(),
        },
        CanonicalEvent {
            step: 4,
            t: 0,
            tid: "T0".to_string(),
            kind: EventKind::Step,
            op: "line".to_string(),
            loc: "app.py:4".to_string(),
            res: String::new(),
            detail: String::new(),
        },
    ];
    let serialized = serialize_events(&events).unwrap();
    fs::write(run_dir.join("events.jsonl"), serialized).unwrap();

    let mock_py = proj.path().join("mock_python.sh");
    fs::write(
        &mock_py,
        r#"#!/bin/sh
if [ "$1" = "-c" ]; then
  echo "3.12.0"
  echo "1"
  exit 0
fi
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
fork_step=$(sed -n 's/.*"forkFromStep": *\([0-9]*\).*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":0,"tid":"T0","kind":"STEP","op":"line","loc":"app.py:1","res":"","detail":""}
{"step":2,"t":0,"tid":"T0","kind":"STEP","op":"line","loc":"app.py:2","res":"","detail":""}
{"step":3,"t":0,"tid":"T0","kind":"STEP","op":"line","loc":"app.py:3","res":"","detail":""}
{"step":4,"t":0,"tid":"T0","kind":"STEP","op":"line","loc":"app.py:4","res":"","detail":""}
EOF
if [ "$fork_step" = "2" ] || [ "$fork_step" = "4" ]; then
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":3,"virtualTimeNs":0,"failure":{"kind":"assertion","message":"boom at $fork_step","step":3,"thread":"T0","location":"app.py:3","deadlock":null,"divergence":null}}
EOF
  exit 1
else
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":3,"virtualTimeNs":0,"failure":null}
EOF
  exit 0
fi
"#,
    )
    .unwrap();
    let mut perms = fs::metadata(&mock_py).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&mock_py, perms).unwrap();

    let rec = RunRecord {
        format_version: 1,
        run_id: run_id.clone(),
        runtime: RuntimeKind::Python,
        runtime_version: "3.12.0".to_string(),
        target: "app.py::test_race".to_string(),
        command: vec![mock_py.to_string_lossy().into_owned()],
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
        steps: 4,
        virtual_time_ns: 0,
        event_count: events.len() as u64,
        event_hash: "sha256:parent".to_string(),
        failure: None,
        started_at_utc: "2026-12-09T00:00:00Z".to_string(),
        duration_ms: 5,
        detect_external_io: false,
        fail_on_external_io: false,
        fault_inject: Vec::new(),
        granularity: "full".to_string(),
        virtual_cpus: DEFAULT_VIRTUAL_CPUS,
        timezone: DEFAULT_TIMEZONE.to_string(),
        locale: DEFAULT_LOCALE.to_string(),
        perturbations: Default::default(),
    };
    store.write_run_record(&run_dir, &rec).unwrap();

    // Text mode with early stop (steps 1 -> pass, 2 -> fail, stops at 2)
    let text_out = Command::new(rewind_bin())
        .args([
            "fork-sweep",
            "dead",
            "--from",
            "1",
            "--to",
            "4",
            "--strategy",
            "wakeup",
            "--python",
        ])
        .arg(&mock_py)
        .current_dir(proj.path())
        .output()
        .unwrap();
    assert_eq!(text_out.status.code(), Some(1));
    let txt = String::from_utf8_lossy(&text_out.stdout);
    assert!(txt.contains("fork-sweep deadbeef [1..=4 stride=1]: 2 executed, 1 passed, 1 failed"));
    assert!(txt.contains("next: rewind where "));
    assert!(txt.contains("next: rewind replay "));
    assert!(txt.contains("next: rewind events "));

    // JSON mode with --keep-going and --strategy pct-sync (collects steps 2 and 4)
    let json_out = Command::new(rewind_bin())
        .args([
            "fork-sweep",
            "deadbeef",
            "--from",
            "1",
            "--to",
            "10",
            "--strategy",
            "pct-sync",
            "--keep-going",
            "--json",
            "--python",
        ])
        .arg(&mock_py)
        .current_dir(proj.path())
        .output()
        .unwrap();
    assert_eq!(json_out.status.code(), Some(1));
    let parsed: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(parsed["parentRunId"], "deadbeef");
    assert_eq!(parsed["fromStep"], 1);
    assert_eq!(parsed["toStep"], 4);
    assert_eq!(parsed["totalExecuted"], 4);
    assert_eq!(parsed["passed"], 2);
    assert_eq!(parsed["failedRuns"].as_array().unwrap().len(), 2);
    assert_eq!(parsed["firstFailure"]["forkFromStep"], 2);
    assert_eq!(parsed["firstFailure"]["strategy"], "pct-sync");
    let next = parsed["next"].as_array().unwrap();
    assert_eq!(next.len(), 3);
    assert!(next[0].as_str().unwrap().starts_with("rewind where "));
    assert!(next[1].as_str().unwrap().starts_with("rewind replay "));
    assert!(next[2].as_str().unwrap().starts_with("rewind events "));
}
