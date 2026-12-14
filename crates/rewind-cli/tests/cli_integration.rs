use rewind_core::events::{compute_event_hash, serialize_events};
use rewind_core::schedule::{DecisionKind, Schedule, ScheduleStep};
use rewind_core::schema::{
    CanonicalEvent, EventKind, FailureInfo, PerturbationConfig, RunRecord, RunStatus, RuntimeKind,
    StrategyKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
};
use rewind_core::store::RunStore;
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};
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

fn rewind_bin() -> PathBuf {
    let raw = std::env::var("CARGO_BIN_EXE_rewind")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| option_env!("CARGO_BIN_EXE_rewind").map(str::to_string))
        .expect("CARGO_BIN_EXE_rewind not set");
    let p = absolutize_path(PathBuf::from(raw));
    fs::canonicalize(&p).unwrap_or(p)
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
    assert!(stdout.contains("why-no-repro"));
    assert!(stdout.contains("replay"));
    assert!(stdout.contains("fork"));
    assert!(stdout.contains("fork-sweep"));
    assert!(stdout.contains("jvm"));
    assert!(stdout.contains("py"));
    assert!(stdout.contains("bisect-order"));
    assert!(stdout.contains("bisect-parallel"));
    assert!(stdout.contains("minimize"));
    assert!(stdout.contains("diff-runs"));
    assert!(stdout.contains("diff-artifacts"));
    assert!(stdout.contains("install-skills"));
    assert!(stdout.contains("uninstall-plugin"));
    assert!(stdout.contains("install-gradle"));
    for sub in [
        "confirm",
        "sleep-sweep",
        "bisect-time",
        "sweep-queue-delay",
        "fault-spec",
        "sweep-env",
        "replay-fork",
        "cluster",
        "scan",
        "audit-blindspots",
        "why-failed",
        "audit-classpath",
        "bisect-tasks",
        "verify-cache",
        "verify-inputs",
        "verify-normalizers",
        "fuzz-inputs",
        "audit-relocatability",
        "diff-build-inputs",
        "suggest-task-annotations",
        "bisect-change",
        "check-history",
        "prove",
        "prove-build",
        "audit-build-syscalls",
        "snapshot-doctor",
        "jdk-fetch",
    ] {
        assert!(
            stdout.contains(sub),
            "rewind --help missing `{sub}`:\n{stdout}"
        );
    }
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
    // Complete command: run from the project with the Test task resolving the classpath.
    assert!(text.contains(
        " && rewind check --runtime jvm --junit --gradle-task :app:test --seeds 50 -- com.example.RaceTest#flaky"
    ));
    assert!(text.contains("next: rewind why-failed --dir"));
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
    assert_eq!(next.len(), 3);
    assert!(next[0]
        .as_str()
        .unwrap()
        .contains("com.example.RaceTest#flaky"));
    assert!(next[1]
        .as_str()
        .unwrap()
        .starts_with("rewind why-failed --dir"));
    assert!(next[2]
        .as_str()
        .unwrap()
        .starts_with("rewind check-build --dir"));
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
{"status":"fail","exitCode":1,"steps":3,"virtualTimeNs":0,"failure":{"kind":"assertion","message":"boom at $fork_step","step":3,"thread":"T0","location":{"file":"app.py","line":3,"function":null},"deadlock":null,"divergence":null}}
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

#[test]
fn diff_runs_cli_auto_resolves_cross_store_and_emits_context_and_pointers() {
    let proj = tempdir().unwrap();
    let store_rt = RunStore::new(proj.path().join(".rewind-rt/runs"));
    let store_gradle = RunStore::new(proj.path().join(".rewind/runs"));

    let (id_a, dir_a) = store_rt.allocate_run_dir("abcd1111").unwrap();
    let (id_b, dir_b) = store_gradle.allocate_run_dir("efgh2222").unwrap();

    let events_a = vec![
        CanonicalEvent {
            step: 0,
            t: 0,
            tid: "main".to_string(),
            kind: EventKind::RunStart,
            op: "start".to_string(),
            loc: String::new(),
            res: String::new(),
            detail: "seed=1".to_string(),
        },
        CanonicalEvent {
            step: 1,
            t: 50,
            tid: "T1".to_string(),
            kind: EventKind::SyncAcquire,
            op: "lock".to_string(),
            loc: "App.java:10".to_string(),
            res: "lockA".to_string(),
            detail: String::new(),
        },
        CanonicalEvent {
            step: 2,
            t: 100,
            tid: "T1".to_string(),
            kind: EventKind::MemRead,
            op: "getfield".to_string(),
            loc: "App.java:11".to_string(),
            res: "Counter.n".to_string(),
            detail: String::new(),
        },
        CanonicalEvent {
            step: 3,
            t: 200,
            tid: "T1".to_string(),
            kind: EventKind::Sleep,
            op: "sleep".to_string(),
            loc: "App.java:12".to_string(),
            res: String::new(),
            detail: "100ns".to_string(),
        },
    ];
    let events_b = vec![
        CanonicalEvent {
            step: 0,
            t: 0,
            tid: "main".to_string(),
            kind: EventKind::RunStart,
            op: "start".to_string(),
            loc: String::new(),
            res: String::new(),
            detail: "seed=2".to_string(),
        },
        CanonicalEvent {
            step: 1,
            t: 50,
            tid: "T1".to_string(),
            kind: EventKind::SyncAcquire,
            op: "lock".to_string(),
            loc: "App.java:10".to_string(),
            res: "lockA".to_string(),
            detail: String::new(),
        },
        CanonicalEvent {
            step: 2,
            t: 150,
            tid: "T2".to_string(),
            kind: EventKind::MemWrite,
            op: "putfield".to_string(),
            loc: "App.java:20".to_string(),
            res: "Counter.n".to_string(),
            detail: "val=9".to_string(),
        },
        CanonicalEvent {
            step: 3,
            t: 300,
            tid: "T2".to_string(),
            kind: EventKind::SyncBlock,
            op: "wait".to_string(),
            loc: "App.java:21".to_string(),
            res: "lockOnlyB".to_string(),
            detail: String::new(),
        },
    ];

    let bytes_a = serialize_events(&events_a).unwrap();
    let bytes_b = serialize_events(&events_b).unwrap();
    fs::write(dir_a.join("events.jsonl"), &bytes_a).unwrap();
    fs::write(dir_b.join("events.jsonl"), &bytes_b).unwrap();

    let rec_a = RunRecord {
        format_version: 1,
        run_id: id_a.clone(),
        runtime: RuntimeKind::Jvm,
        runtime_version: "21".to_string(),
        target: "com.example.AppTest#testRace".to_string(),
        command: vec!["java".to_string()],
        inputs_hash: "sha256:00".to_string(),
        strategy: StrategyKind::Pct,
        seed: 1,
        depth: 3,
        max_steps: 1000,
        timeout_virtual_ns: 30_000_000_000,
        parent_run_id: None,
        fork_from_step: None,
        status: RunStatus::Pass,
        exit_code: 0,
        steps: 3,
        virtual_time_ns: 200,
        event_count: events_a.len() as u64,
        event_hash: compute_event_hash(&bytes_a),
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
        perturbations: Default::default(),
    };
    let mut rec_b = rec_a.clone();
    rec_b.run_id = id_b.clone();
    rec_b.seed = 2;
    rec_b.status = RunStatus::Fail;
    rec_b.exit_code = 1;
    rec_b.virtual_time_ns = 300;
    rec_b.event_count = events_b.len() as u64;
    rec_b.event_hash = compute_event_hash(&bytes_b);
    rec_b.failure = Some(FailureInfo {
        kind: "assertion_error".to_string(),
        message: "race failed".to_string(),
        step: Some(3),
        thread: Some("T2".to_string()),
        location: None,
        deadlock: None,
        divergence: None,
    });

    store_rt.write_run_record(&dir_a, &rec_a).unwrap();
    store_gradle.write_run_record(&dir_b, &rec_b).unwrap();

    // Diverged text mode across `.rewind-rt/runs` and `.rewind/runs`
    let text_out = Command::new(rewind_bin())
        .args(["diff-runs", "abcd", "efgh", "--context", "1"])
        .current_dir(proj.path())
        .output()
        .unwrap();
    assert_eq!(text_out.status.code(), Some(0));
    let txt = String::from_utf8_lossy(&text_out.stdout);
    assert!(txt.contains("abcd1111"));
    assert!(txt.contains("efgh2222"));
    assert!(txt.contains("first divergence: step=2 index=2"));
    assert!(txt.contains("> [   2]"));
    assert!(txt.contains("only_blocked_in_b=[lockOnlyB]"));
    assert!(txt.contains("field Counter.n"));
    assert!(txt.contains("clock: a=200ns b=300ns delta=100ns"));
    assert!(txt.contains("next: rewind where efgh2222 --step 2"));
    assert!(txt.contains("next: rewind events efgh2222 --from 1 --to 3"));

    // Diverged JSON mode
    let json_out = Command::new(rewind_bin())
        .args(["diff-runs", "abcd1111", "efgh2222", "--context", "1", "--json"])
        .current_dir(proj.path())
        .output()
        .unwrap();
    assert_eq!(json_out.status.code(), Some(0));
    let parsed: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(parsed["identical"], false);
    assert_eq!(parsed["firstDivergence"]["step"], 2);
    assert_eq!(parsed["contextRows"].as_array().unwrap().len(), 3);
    assert!(parsed["storeDirA"].as_str().unwrap().ends_with(".rewind-rt/runs"));
    assert!(parsed["storeDirB"].as_str().unwrap().ends_with(".rewind/runs"));
    assert_eq!(parsed["next"][0], "rewind where efgh2222 --step 2");
    assert_eq!(parsed["next"][1], "rewind events efgh2222 --from 1 --to 3");

    // Identical self-diff JSON mode
    let ident_out = Command::new(rewind_bin())
        .args(["diff-runs", "abcd", "abcd", "--json"])
        .current_dir(proj.path())
        .output()
        .unwrap();
    assert_eq!(ident_out.status.code(), Some(0));
    let ident: Value = serde_json::from_slice(&ident_out.stdout).unwrap();
    assert_eq!(ident["identical"], true);
    assert_eq!(ident["next"][0], "rewind where abcd1111");
    assert_eq!(ident["next"][1], "rewind events abcd1111");
}

#[cfg(unix)]
#[test]
fn minimize_cli_reduces_switches_with_mock_python_and_emits_pointers() {
    use std::os::unix::fs::PermissionsExt;

    let proj = tempdir().unwrap();
    let store_dir = proj.path().join(".rewind-rt/runs");
    let store = RunStore::new(store_dir);
    let (orig_id, orig_dir) = store.allocate_run_dir("deadface").unwrap();

    // 6 steps, 4 switches: 1 -> 1 -> 2 -> 1 -> 2 -> 1
    let orig_steps: Vec<ScheduleStep> = [1u32, 1, 2, 1, 2, 1]
        .into_iter()
        .map(|tid| ScheduleStep {
            thread_id: tid,
            kind: DecisionKind::Run,
            clock_advance_ns: None,
        })
        .collect();
    Schedule::new(5, orig_steps)
        .write_to_file(&orig_dir.join("schedule.bin"))
        .unwrap();

    let events = vec![CanonicalEvent {
        step: 0,
        t: 0,
        tid: "T0".to_string(),
        kind: EventKind::RunStart,
        op: "start".to_string(),
        loc: String::new(),
        res: String::new(),
        detail: String::new(),
    }];
    let events_bytes = serialize_events(&events).unwrap();
    fs::write(orig_dir.join("events.jsonl"), &events_bytes).unwrap();

    let mock_py = proj.path().join("mock_python_min.sh");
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
parent_sched=$(sed -n 's/.*"parentSchedulePath": *"\([^"]*\)".*/\1/p' "$cfg")
fork_step=$(sed -n 's/.*"forkFromStep": *\([0-9]*\).*/\1/p' "$cfg")

cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
EOF

if [ -z "$fork_step" ] || [ "$fork_step" -eq 0 ]; then
  printf "RWND\001\000\000\000\000\000\000\000\000\000\000\000\001\000\001\000" > "$run_dir/schedule.bin"
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":2,"virtualTimeNs":0,"failure":null}
EOF
  exit 0
fi

dd if="$parent_sched" of="$run_dir/schedule.bin" bs=1 count=$((16 + 2 * fork_step)) 2>/dev/null
bytes=$(od -An -tu1 -j 16 "$run_dir/schedule.bin" | tr -s ' \n' ' ')
set -- $bytes
prev=""
found=0
idx=0
for b in "$@"; do
  if [ $((idx % 2)) -eq 0 ]; then
    if [ "$prev" = "1" ] && [ "$b" = "2" ]; then
      found=1
    fi
    prev="$b"
  fi
  idx=$((idx + 1))
done

if [ "$found" -eq 1 ]; then
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":$fork_step,"virtualTimeNs":0,"failure":{"kind":"assertion_error","message":"switch 1->2 race","step":$fork_step,"thread":"T2","location":{"file":"race.py","line":4,"function":"test_bug"},"deadlock":null,"divergence":null}}
EOF
  exit 1
else
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":$fork_step,"virtualTimeNs":0,"failure":null}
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
        run_id: orig_id.clone(),
        runtime: RuntimeKind::Python,
        runtime_version: "3.12.0".to_string(),
        target: "race.py::test_bug".to_string(),
        command: vec![mock_py.to_string_lossy().into_owned()],
        inputs_hash: "sha256:00".to_string(),
        strategy: StrategyKind::Pct,
        seed: 5,
        depth: 3,
        max_steps: 1000,
        timeout_virtual_ns: 30_000_000_000,
        parent_run_id: None,
        fork_from_step: None,
        status: RunStatus::Fail,
        exit_code: 1,
        steps: 6,
        virtual_time_ns: 0,
        event_count: 1,
        event_hash: compute_event_hash(&events_bytes),
        failure: Some(FailureInfo {
            kind: "assertion_error".to_string(),
            message: "switch 1->2 race".to_string(),
            step: Some(6),
            thread: Some("T2".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        }),
        started_at_utc: "2026-12-09T00:00:00Z".to_string(),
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
        perturbations: Default::default(),
    };
    store.write_run_record(&orig_dir, &rec).unwrap();

    // Text mode
    let text_out = Command::new(rewind_bin())
        .args(["minimize", "dead", "--max-runs", "50", "--python"])
        .arg(&mock_py)
        .current_dir(proj.path())
        .output()
        .unwrap();
    assert_eq!(text_out.status.code(), Some(0));
    let txt = String::from_utf8_lossy(&text_out.stdout);
    assert!(txt.contains("minimize deadface -> "));
    assert!(txt.contains(": 4 -> 1 switches (status=minimized,"));
    assert!(txt.contains("T1 -> T2"));
    assert!(txt.contains("next: rewind where "));
    assert!(txt.contains("next: rewind diff-runs deadface "));

    // JSON mode
    let json_out = Command::new(rewind_bin())
        .args(["minimize", "deadface", "--max-runs", "50", "--json", "--python"])
        .arg(&mock_py)
        .current_dir(proj.path())
        .output()
        .unwrap();
    assert_eq!(json_out.status.code(), Some(0));
    let parsed: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(parsed["status"], "minimized");
    assert_eq!(parsed["originalRunId"], "deadface");
    assert_eq!(parsed["originalSwitches"], 4);
    assert_eq!(parsed["minimizedSwitches"], 1);
    assert!(parsed["minimizedSteps"].as_u64().unwrap() < parsed["originalSteps"].as_u64().unwrap());
    assert_eq!(parsed["minimalSwitchPoints"].as_array().unwrap().len(), 1);
    assert!(parsed["storeDir"].as_str().unwrap().ends_with(".rewind-rt/runs"));
    let next = parsed["next"].as_array().unwrap();
    assert_eq!(next.len(), 2);
    assert!(next[0].as_str().unwrap().starts_with("rewind where "));
    assert!(next[1].as_str().unwrap().starts_with("rewind diff-runs deadface "));
}

#[test]
fn bisect_parallel_cli_help_and_mock_python_collision_end_to_end() {
    let help_out = Command::new(rewind_bin())
        .args(["bisect-parallel", "--help"])
        .output()
        .expect("run rewind bisect-parallel --help");
    assert!(help_out.status.success());
    let help_txt = String::from_utf8_lossy(&help_out.stdout);
    for flag in ["--jobs", "--max-runs", "--strategy", "--json", "--store"] {
        assert!(help_txt.contains(flag), "missing {flag} in help:\n{help_txt}");
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let proj = tempdir().unwrap();
        let lock_dir = proj.path().join("shared.lock");
        let mock_py = proj.path().join("mock_python_parallel.sh");
        fs::write(
            &mock_py,
            format!(
                r#"#!/bin/sh
if [ "$1" = "-c" ]; then
  echo "3.12.0"
  echo "1"
  exit 0
fi
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
target=$(sed -n 's/.*"target": *"\([^"]*\)".*/\1/p' "$cfg")
lock_dir="{lock}"

cat > "$run_dir/events.jsonl" <<EOF
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}}
EOF

if [ "$target" = "test_b" ] || [ "$target" = "test_e" ]; then
  if mkdir "$lock_dir" 2>/dev/null; then
    trap 'rmdir "$lock_dir" 2>/dev/null || true' EXIT
    sleep 0.25
    cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}}
EOF
    exit 0
  else
    cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{{"kind":"io_collision","message":"$target collided on shared.lock","step":0,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}
EOF
    exit 1
  fi
else
  cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}}
EOF
  exit 0
fi
"#,
                lock = lock_dir.to_string_lossy()
            ),
        )
        .unwrap();
        let mut perms = fs::metadata(&mock_py).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&mock_py, perms).unwrap();

        let json_out = Command::new(rewind_bin())
            .args([
                "bisect-parallel",
                "--runtime",
                "python",
                "--python",
            ])
            .arg(&mock_py)
            .args([
                "--jobs",
                "2",
                "--max-runs",
                "50",
                "--json",
                "--",
                "test_a",
                "test_b",
                "test_c",
                "test_d",
                "test_e",
                "test_f",
            ])
            .current_dir(proj.path())
            .output()
            .unwrap();
        assert_eq!(
            json_out.status.code(),
            Some(1),
            "stderr={}",
            String::from_utf8_lossy(&json_out.stderr)
        );
        let parsed: Value = serde_json::from_slice(&json_out.stdout).unwrap();
        assert_eq!(parsed["status"], "found_pair");
        assert_eq!(parsed["collidingPair"], json!(["test_b", "test_e"]));
        assert_eq!(parsed["minimalSet"], json!(["test_b", "test_e"]));
        let failing_ids: Vec<String> = parsed["failingRunIds"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert!(!failing_ids.is_empty());
        let next = parsed["next"].as_array().unwrap();
        assert!(next[0].as_str().unwrap().starts_with("rewind where "));
        assert!(next[1].as_str().unwrap().starts_with("rewind replay "));
        assert!(next[2]
            .as_str()
            .unwrap()
            .contains("rewind check --runtime python"));

        let store = RunStore::new(proj.path().join(".rewind-rt/runs"));
        let stored: Vec<String> = store
            .list_runs(None, None, 100)
            .unwrap()
            .into_iter()
            .map(|r| r.run_id)
            .collect();
        assert_eq!(stored.len(), failing_ids.len());
        for fid in &failing_ids {
            assert!(stored.contains(fid));
        }
    }
}

fn build_minimal_classfile(
    this_class: &str,
    methods: &[(&str, &str)],
) -> Vec<u8> {
    struct Cp {
        bytes: Vec<u8>,
        next_idx: u16,
    }
    impl Cp {
        fn add_utf8(&mut self, s: &str) -> u16 {
            let idx = self.next_idx;
            self.next_idx += 1;
            self.bytes.push(1u8); // CONSTANT_Utf8
            let b = s.as_bytes();
            self.bytes.extend_from_slice(&(b.len() as u16).to_be_bytes());
            self.bytes.extend_from_slice(b);
            idx
        }
        fn add_class(&mut self, name: &str) -> u16 {
            let name_idx = self.add_utf8(name);
            let idx = self.next_idx;
            self.next_idx += 1;
            self.bytes.push(7u8); // CONSTANT_Class
            self.bytes.extend_from_slice(&name_idx.to_be_bytes());
            idx
        }
    }

    let mut cp = Cp {
        bytes: Vec::new(),
        next_idx: 1,
    };
    let this_cp = cp.add_class(this_class);
    let super_cp = cp.add_class("java/lang/Object");

    let mut method_entries = Vec::new();
    for &(name, desc) in methods {
        let n = cp.add_utf8(name);
        let d = cp.add_utf8(desc);
        method_entries.push((0x0001u16, n, d));
    }

    let mut out = Vec::new();
    out.extend_from_slice(&0xCAFE_BABEu32.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&61u16.to_be_bytes());
    out.extend_from_slice(&cp.next_idx.to_be_bytes());
    out.extend_from_slice(&cp.bytes);
    out.extend_from_slice(&0x0021u16.to_be_bytes());
    out.extend_from_slice(&this_cp.to_be_bytes());
    out.extend_from_slice(&super_cp.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes()); // interfaces_count
    out.extend_from_slice(&0u16.to_be_bytes()); // fields_count
    out.extend_from_slice(&(method_entries.len() as u16).to_be_bytes());
    for (flags, n, d) in method_entries {
        out.extend_from_slice(&flags.to_be_bytes());
        out.extend_from_slice(&n.to_be_bytes());
        out.extend_from_slice(&d.to_be_bytes());
        out.extend_from_slice(&0u16.to_be_bytes()); // attributes_count
    }
    out.extend_from_slice(&0u16.to_be_bytes()); // class attributes_count
    out
}

#[test]
fn diagnose_classifies_infra_lock_timeout_and_code_nosuchmethod_with_log() {
    let proj = tempdir().unwrap();
    let log_infra = proj.path().join("infra.log");
    fs::write(
        &log_infra,
        "FAILURE: Build failed with an exception.\n\
         Timeout waiting to lock artifact cache (/Users/ci/.gradle/caches).\n",
    )
    .unwrap();

    let infra_txt = Command::new(rewind_bin())
        .args(["diagnose", "--dir"])
        .arg(proj.path())
        .arg("--log")
        .arg(&log_infra)
        .output()
        .unwrap();
    assert!(infra_txt.status.success());
    let txt = String::from_utf8_lossy(&infra_txt.stdout);
    assert!(txt.contains("[infra] Gradle Lock Timeout"), "txt={txt}");
    assert!(txt.contains("next: ./gradlew --stop"), "txt={txt}");
    assert!(txt.contains("next: rewind why-failed"), "txt={txt}");

    let log_code = proj.path().join("code.log");
    fs::write(
        &log_code,
        "java.lang.NoSuchMethodError: 'void com.example.Helper.run(java.lang.String)'\n",
    )
    .unwrap();

    let code_json = Command::new(rewind_bin())
        .args(["diagnose", "--dir"])
        .arg(proj.path())
        .args(["--log"])
        .arg(&log_code)
        .arg("--json")
        .output()
        .unwrap();
    assert!(code_json.status.success());
    let parsed: Value = serde_json::from_slice(&code_json.stdout).unwrap();
    assert_eq!(parsed["failure_classifications"][0]["category"], "code");
    assert_eq!(
        parsed["failure_classifications"][0]["id"],
        "classpath_abi_linkage"
    );
    let next = parsed["next"].as_array().unwrap();
    assert!(next
        .iter()
        .any(|v| v.as_str().unwrap().contains("rewind audit-classpath")));
}

#[test]
fn diagnose_configuration_failure_points_at_script_line_and_rerun() {
    let proj = tempdir().unwrap();
    let log = proj.path().join("cfg.log");
    fs::write(
        &log,
        "FAILURE: Build failed with an exception.\n\n\
         * Where:\nBuild file '/w/app/build.gradle' line: 42\n\n\
         * What went wrong:\nA problem occurred evaluating root project 'app'.\n\
         > Could not get unknown property 'releaseVersion' for root project 'app' of type org.gradle.api.Project.\n\n\
         * Try:\n> Run with --stacktrace option to get the stack trace.\n\n\
         BUILD FAILED in 2s\n",
    )
    .unwrap();

    let out = Command::new(rewind_bin())
        .args(["diagnose", "--dir"])
        .arg(proj.path())
        .arg("--log")
        .arg(&log)
        .output()
        .unwrap();
    assert!(out.status.success());
    let txt = String::from_utf8_lossy(&out.stdout);
    let next: Vec<&str> = txt.lines().filter_map(|l| l.strip_prefix("next: ")).collect();
    assert_eq!(next.first().copied(), Some("edit /w/app/build.gradle:42"), "txt={txt}");
    assert!(
        next.iter().any(|n| n.ends_with("./gradlew help --stacktrace")),
        "txt={txt}"
    );
    assert!(!next.contains(&"rewind ls"), "txt={txt}");
}

#[test]
fn diff_artifacts_classifies_properties_lambda_reordered_abs_path_and_writers() {
    let dir = tempdir().unwrap();
    let jar_a = dir.path().join("a.jar");
    let jar_b = dir.path().join("b.jar");
    let writers = dir.path().join("writers.json");

    fs::write(
        &jar_a,
        build_stored_zip(&[
            (
                "META-INF/build.properties",
                b"#Wed Dec 09 12:00:00 UTC 2026\nversion=1.0\n",
                0x0800,
                0x5821,
            ),
            ("pkg/App$$Lambda$1.class", b"class App$$Lambda$1", 0x0800, 0x5821),
            (
                "META-INF/services/com.acme.Spi",
                b"com.acme.ImplB\ncom.acme.ImplA\n",
                0x0800,
                0x5821,
            ),
            (
                "META-INF/paths.txt",
                b"root=/Users/alice/workspace/project\n",
                0x0800,
                0x5821,
            ),
        ]),
    )
    .unwrap();

    fs::write(
        &jar_b,
        build_stored_zip(&[
            (
                "META-INF/build.properties",
                b"#Thu Dec 10 13:00:00 UTC 2026\nversion=1.0\n",
                0x0800,
                0x5821,
            ),
            ("pkg/App$$Lambda$12.class", b"class App$$Lambda$12", 0x0800, 0x5821),
            (
                "META-INF/services/com.acme.Spi",
                b"com.acme.ImplA\ncom.acme.ImplB\n",
                0x0800,
                0x5821,
            ),
            (
                "META-INF/paths.txt",
                b"root=/Users/bob/workspace/project\n",
                0x0800,
                0x5821,
            ),
        ]),
    )
    .unwrap();

    fs::write(
        &writers,
        serde_json::to_string_pretty(&json!({
            "artifactWriters": {
                "META-INF/paths.txt": ":generateManifest",
                "META-INF/build.properties": ":writeProperties"
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let txt_out = Command::new(rewind_bin())
        .arg("diff-artifacts")
        .arg(&jar_a)
        .arg(&jar_b)
        .arg("--writers")
        .arg(&writers)
        .output()
        .unwrap();
    assert_eq!(txt_out.status.code(), Some(1));
    let txt = String::from_utf8_lossy(&txt_out.stdout);
    assert!(txt.contains("timestamp"), "txt={txt}");
    assert!(txt.contains("lambda_numbering"), "txt={txt}");
    assert!(txt.contains("reordered_lines"), "txt={txt}");
    assert!(txt.contains("embedded_absolute_path"), "txt={txt}");
    assert!(txt.contains("writer=:generateManifest"), "txt={txt}");

    let json_out = Command::new(rewind_bin())
        .arg("diff-artifacts")
        .arg(&jar_a)
        .arg(&jar_b)
        .arg("--writers")
        .arg(&writers)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(json_out.status.code(), Some(1));
    let parsed: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    let cats: Vec<&str> = parsed["categories"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    for expected in [
        "timestamp",
        "embedded_absolute_path",
        "reordered_lines",
        "lambda_numbering",
    ] {
        assert!(cats.contains(&expected), "missing {expected} in {cats:?}");
    }
    let diffs = parsed["entryDiffs"].as_array().unwrap();
    assert!(diffs
        .iter()
        .any(|d| d["path"] == "META-INF/paths.txt" && d["writerTask"] == ":generateManifest"));
}

#[test]
fn scan_cli_reports_java_kotlin_and_python_smells_and_next_pointers() {
    let dir = tempdir().unwrap();
    let java_dir = dir.path().join("src/test/java/com/acme");
    let kt_dir = dir.path().join("src/test/kotlin/com/acme");
    let py_dir = dir.path().join("tests");
    fs::create_dir_all(&java_dir).unwrap();
    fs::create_dir_all(&kt_dir).unwrap();
    fs::create_dir_all(&py_dir).unwrap();

    fs::write(
        java_dir.join("TimerTest.java"),
        "package com.acme;\npublic class TimerTest {\n  private static int counter = 0;\n  public void testIt() throws Exception {\n    Thread.sleep(25);\n  }\n}\n",
    )
    .unwrap();
    fs::write(
        kt_dir.join("KtFlakyTest.kt"),
        "package com.acme\nimport kotlin.random.Random\nclass KtFlakyTest {\n  fun testRand() { val x = Random.nextInt(); Thread.sleep(10) }\n}\n",
    )
    .unwrap();
    fs::write(
        py_dir.join("test_flaky.py"),
        "import time, random\ndef test_sleep():\n    time.sleep(0.05)\n    return random.randint(1, 10)\n",
    )
    .unwrap();

    let out = Command::new(rewind_bin())
        .args(["scan", "--dir"])
        .arg(dir.path())
        .args(["--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["filesScanned"], 3);
    assert!(parsed["totalFindings"].as_u64().unwrap() >= 3);
    let langs: Vec<&str> = parsed["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["language"].as_str().unwrap())
        .collect();
    assert!(langs.contains(&"java"));
    assert!(langs.contains(&"kotlin"));
    assert!(langs.contains(&"python"));
    assert!(!parsed["next"].as_array().unwrap().is_empty());
}

#[test]
fn audit_classpath_cli_resolves_nosuchmethoderror_across_two_jars() {
    let dir = tempdir().unwrap();
    let jar_old = dir.path().join("old.jar");
    let jar_new = dir.path().join("new.jar");

    let cls_old = build_minimal_classfile("com/acme/Helper", &[("ping", "()V")]);
    let cls_new = build_minimal_classfile(
        "com/acme/Helper",
        &[("ping", "()V"), ("run", "(Ljava/lang/String;)V")],
    );

    fs::write(
        &jar_old,
        build_stored_zip(&[("com/acme/Helper.class", &cls_old, 0x0800, 0x5821)]),
    )
    .unwrap();
    fs::write(
        &jar_new,
        build_stored_zip(&[("com/acme/Helper.class", &cls_new, 0x0800, 0x5821)]),
    )
    .unwrap();

    let cp = std::env::join_paths([&jar_old, &jar_new])
        .unwrap()
        .to_string_lossy()
        .into_owned();

    let out = Command::new(rewind_bin())
        .args([
            "audit-classpath",
            "--cp",
            &cp,
            "--error",
            "java.lang.NoSuchMethodError: 'void com.acme.Helper.run(java.lang.String)'",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["duplicates"].as_array().unwrap().len(), 1);
    assert_eq!(parsed["resolutions"][0]["classFound"], true);
    assert_eq!(parsed["resolutions"][0]["winnerHasMember"], false);
    assert!(parsed["resolutions"][0]["winnerEntry"]
        .as_str()
        .unwrap()
        .ends_with("old.jar"));
    let next = parsed["next"].as_array().unwrap();
    assert!(next[0].as_str().unwrap().starts_with("rewind diff-artifacts "));
}

#[test]
fn why_failed_diff_build_inputs_and_suggest_task_annotations_cli_end_to_end() {
    let proj = tempdir().unwrap();
    let reports = proj.path().join("build/reports/rewind");
    fs::create_dir_all(&reports).unwrap();

    fs::write(
        reports.join("failure-report.json"),
        serde_json::to_string_pretty(&json!({
            "schemaVersion": "rewind-diagnose/v1",
            "status": "failed",
            "kind": "task_failure",
            "executedTasks": [":gen:generate", ":app:compileJava"],
            "failedTasks": [{
                "path": ":app:compileJava",
                "message": "NoSuchFileException: build/generated/schema.json"
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    fs::write(
        reports.join("task-io-manifest.json"),
        serde_json::to_string_pretty(&json!({
            "schemaVersion": "rewind-task-io/v1",
            "tasks": [
                {
                    "taskPath": ":gen:generate",
                    "inputFiles": { "src/schema.yaml": "sha256:001" },
                    "outputFiles": { "build/generated/schema.json": "sha256:002" }
                },
                {
                    "taskPath": ":app:compileJava",
                    "inputFiles": { "build/generated/schema.json": "sha256:002" },
                    "outputFiles": { "build/classes/java/main": "sha256:003" }
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    fs::write(
        reports.join("cache-fingerprints.prev.json"),
        serde_json::to_string_pretty(&json!({
            "schemaVersion": "rewind-cache-fingerprints/v1",
            "tasks": [{
                "taskPath": ":app:compileJava",
                "hasActions": true,
                "outcome": "EXECUTED",
                "inputProperties": {"target": "17"},
                "inputFiles": [
                    {"path": "src/Main.java", "size": 100, "mtimeMillis": 1000, "sha256": "aaa"}
                ],
                "dependencyHashes": {"com.acme:lib:1.0": "111"},
                "absolutePathLeaks": []
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    fs::write(
        reports.join("cache-fingerprints.json"),
        serde_json::to_string_pretty(&json!({
            "schemaVersion": "rewind-cache-fingerprints/v1",
            "tasks": [{
                "taskPath": ":app:compileJava",
                "hasActions": true,
                "outcome": "EXECUTED",
                "executionReasons": ["Input property 'target' has changed."],
                "inputProperties": {"target": "21"},
                "inputFiles": [
                    {"path": "src/Main.java", "size": 120, "mtimeMillis": 2000, "sha256": "bbb"}
                ],
                "dependencyHashes": {"com.acme:lib:1.0": "222"},
                "absolutePathLeaks": [{
                    "propertyKey": "outDir",
                    "matchedKind": "unix_home_path",
                    "value": "/Users/dev/project/out"
                }]
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    fs::write(
        reports.join("hermeticity-report.json"),
        serde_json::to_string_pretty(&json!({
            "schemaVersion": "rewind-hermeticity/v1",
            "taskOverlaps": [],
            "undeclaredOutputs": [{
                "taskPath": ":gen:generate",
                "writerTaskPath": ":gen:generate",
                "filePath": "build/generated/schema.json",
                "detail": "undeclared output"
            }],
            "cacheAudit": {
                "notUpToDateOnRerun": []
            }
        }))
        .unwrap(),
    )
    .unwrap();

    // why-failed
    let wf_out = Command::new(rewind_bin())
        .args(["why-failed", "--dir"])
        .arg(proj.path())
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(
        wf_out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&wf_out.stderr)
    );
    let wf: Value = serde_json::from_slice(&wf_out.stdout).unwrap();
    assert_eq!(wf["failedTasks"], json!([":app:compileJava"]));
    assert_eq!(wf["missingProducers"][0]["producerTask"], ":gen:generate");
    assert!(!wf["next"].as_array().unwrap().is_empty());

    // diff-build-inputs
    let db_out = Command::new(rewind_bin())
        .args(["diff-build-inputs", "--dir"])
        .arg(proj.path())
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(db_out.status.code(), Some(0));
    let db: Value = serde_json::from_slice(&db_out.stdout).unwrap();
    assert_eq!(db["tasksWithChanges"], 1);
    assert_eq!(db["absolutePathLeaksCount"], 1);
    assert!(!db["next"].as_array().unwrap().is_empty());

    // suggest-task-annotations
    let st_out = Command::new(rewind_bin())
        .args(["suggest-task-annotations", "--dir"])
        .arg(proj.path())
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(st_out.status.code(), Some(0));
    let st: Value = serde_json::from_slice(&st_out.stdout).unwrap();
    assert!(st["totalSuggestions"].as_u64().unwrap() >= 2);
    assert!(!st["next"].as_array().unwrap().is_empty());
}

#[test]
fn cluster_replay_fork_and_audit_blindspots_cli_end_to_end() {
    let proj = tempdir().unwrap();

    // 1. cluster
    let store_dir = proj.path().join(".rewind-rt/runs");
    let store = RunStore::new(store_dir);
    let make_rec = |id: &str, seed: u64, status: RunStatus, msg: Option<&str>| RunRecord {
        format_version: 1,
        run_id: id.to_string(),
        runtime: RuntimeKind::Jvm,
        runtime_version: "21".to_string(),
        target: "com.example.RaceTest#test".to_string(),
        command: vec!["java".to_string()],
        inputs_hash: "sha256:00".to_string(),
        strategy: StrategyKind::Pct,
        seed,
        depth: 3,
        max_steps: 100,
        timeout_virtual_ns: 1_000_000_000,
        parent_run_id: None,
        fork_from_step: None,
        status,
        exit_code: if status.is_pass() { 0 } else { 1 },
        steps: 3,
        virtual_time_ns: 0,
        event_count: 3,
        event_hash: format!("sha256:{id}"),
        failure: msg.map(|m| FailureInfo {
            kind: "exception".to_string(),
            message: m.to_string(),
            step: Some(2),
            thread: Some("T1".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        }),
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
        perturbations: Default::default(),
    };
    let fail_evs = serialize_events(&[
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
            t: 10,
            tid: "T1".to_string(),
            kind: EventKind::MemWrite,
            op: "put".to_string(),
            loc: "App.java:20".to_string(),
            res: "x".to_string(),
            detail: String::new(),
        },
        CanonicalEvent {
            step: 2,
            t: 20,
            tid: "T2".to_string(),
            kind: EventKind::MemRead,
            op: "get".to_string(),
            loc: "App.java:10".to_string(),
            res: "x".to_string(),
            detail: String::new(),
        },
    ])
    .unwrap();
    let pass_evs = serialize_events(&[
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
            t: 10,
            tid: "T2".to_string(),
            kind: EventKind::MemRead,
            op: "get".to_string(),
            loc: "App.java:10".to_string(),
            res: "x".to_string(),
            detail: String::new(),
        },
        CanonicalEvent {
            step: 2,
            t: 20,
            tid: "T1".to_string(),
            kind: EventKind::MemWrite,
            op: "put".to_string(),
            loc: "App.java:20".to_string(),
            res: "x".to_string(),
            detail: String::new(),
        },
    ])
    .unwrap();

    let (f1, d1) = store.allocate_run_dir("fail1111").unwrap();
    fs::write(d1.join("events.jsonl"), &fail_evs).unwrap();
    store
        .write_run_record(&d1, &make_rec(&f1, 1, RunStatus::Fail, Some("AssertionError: bad")))
        .unwrap();
    let (p1, d2) = store.allocate_run_dir("pass1111").unwrap();
    fs::write(d2.join("events.jsonl"), &pass_evs).unwrap();
    store
        .write_run_record(&d2, &make_rec(&p1, 2, RunStatus::Pass, None))
        .unwrap();

    let cl_out = Command::new(rewind_bin())
        .args(["cluster", "--json"])
        .current_dir(proj.path())
        .output()
        .unwrap();
    assert!(cl_out.status.success());
    let cl: Value = serde_json::from_slice(&cl_out.stdout).unwrap();
    assert_eq!(cl["distinctBugs"], 1);
    assert_eq!(cl["failingRuns"], 1);
    assert_eq!(
        cl["orderingPredicates"][0]["predicate"],
        "App.java:10 before App.java:20"
    );
    assert!(!cl["next"].as_array().unwrap().is_empty());

    // 2. replay-fork --dry-run --json
    let xml_dir = proj.path().join("test-results");
    fs::create_dir_all(&xml_dir).unwrap();
    fs::write(
        xml_dir.join("TEST-com.acme.FirstTest.xml"),
        r#"<testsuite name="com.acme.FirstTest" tests="1" failures="0" errors="0" time="0.1" timestamp="2026-12-10T01:00:01Z" hostname="worker-a"/>"#,
    )
    .unwrap();
    fs::write(
        xml_dir.join("TEST-com.acme.SecondTest.xml"),
        r#"<testsuite name="com.acme.SecondTest" tests="1" failures="1" errors="0" time="0.1" timestamp="2026-12-10T01:00:02Z" hostname="worker-a"/>"#,
    )
    .unwrap();

    let rf_out = Command::new(rewind_bin())
        .args(["replay-fork", "--junit-xml-dir"])
        .arg(&xml_dir)
        .args(["--dry-run", "--json"])
        .output()
        .unwrap();
    assert!(rf_out.status.success());
    let rf: Value = serde_json::from_slice(&rf_out.stdout).unwrap();
    assert_eq!(rf["dryRun"], true);
    assert_eq!(
        rf["plan"]["orderedClasses"],
        json!(["com.acme.FirstTest", "com.acme.SecondTest"])
    );

    // 3. audit-blindspots --manifest ... --syscall-log ... --json
    let manifest_path = proj.path().join("manifest.json");
    let syscall_log = proj.path().join("trace.log");
    fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&json!({
            "filesRead": {
                "config/app.yml": null
            }
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        &syscall_log,
        format!(
            "openat(AT_FDCWD, \"{}/config/app.yml\", O_RDONLY) = 3\n\
             openat(AT_FDCWD, \"{}/native/secret.so\", O_RDONLY) = 4\n",
            proj.path().display(),
            proj.path().display()
        ),
    )
    .unwrap();

    let ab_out = Command::new(rewind_bin())
        .args(["audit-blindspots", "--manifest"])
        .arg(&manifest_path)
        .arg("--syscall-log")
        .arg(&syscall_log)
        .arg("--project-root")
        .arg(proj.path())
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(ab_out.status.code(), Some(1));
    let ab: Value = serde_json::from_slice(&ab_out.stdout).unwrap();
    assert_eq!(ab["coveragePct"], 50.0);
    assert_eq!(ab["unobservedNativeOpens"].as_array().unwrap().len(), 1);
}

#[test]
fn bisect_change_cli_finds_first_bad_commit_in_temp_git_repo() {
    let repo = tempdir().unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(repo.path())
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    git(&["init"]);
    git(&["config", "user.email", "ci@example.com"]);
    git(&["config", "user.name", "CI"]);

    fs::write(repo.path().join("status.txt"), "good\n").unwrap();
    git(&["add", "status.txt"]);
    git(&["commit", "-m", "c1: initial good"]);
    let c1 = git(&["rev-parse", "HEAD"]);

    fs::write(repo.path().join("notes.txt"), "still good\n").unwrap();
    git(&["add", "notes.txt"]);
    git(&["commit", "-m", "c2: docs"]);

    fs::write(repo.path().join("status.txt"), "bad\n").unwrap();
    git(&["add", "status.txt"]);
    git(&["commit", "-m", "c3: break build"]);
    let c3 = git(&["rev-parse", "HEAD"]);

    fs::write(repo.path().join("notes.txt"), "still bad\n").unwrap();
    git(&["add", "notes.txt"]);
    git(&["commit", "-m", "c4: unrelated"]);

    let out = Command::new(rewind_bin())
        .args(["bisect-change", "--dir"])
        .arg(repo.path())
        .args(["--good", &c1, "--bad", "HEAD", "--json", "--", "grep", "-q", "good", "status.txt"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(1),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["firstBadCommit"]["sha"], c3);
    assert_eq!(parsed["firstBadCommit"]["subject"], "c3: break build");
    assert!(!parsed["next"].as_array().unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn check_exhaustive_guided_confirm_sleep_time_and_env_sweeps_mock_python_e2e() {
    use std::os::unix::fs::PermissionsExt;

    let proj = tempdir().unwrap();

    // 1. check --strategy exhaustive --max-preemptions 1 and --strategy guided
    let mock_search = proj.path().join("mock_search.sh");
    fs::write(
        &mock_search,
        r#"#!/bin/sh
if [ "$1" = "-c" ]; then
  echo "3.12.0"
  echo "1"
  exit 0
fi
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
strategy=$(sed -n 's/.*"strategy": *"\([^"]*\)".*/\1/p' "$cfg")
seed=$(sed -n 's/.*"seed": *\([0-9]*\).*/\1/p' "$cfg")
fork_step=$(sed -n 's/.*"forkFromStep": *\([0-9]*\).*/\1/p' "$cfg")

printf "RWND\001\000\000\000\000\000\000\000\000\000\000\000\001\000\001\000\002\000" > "$run_dir/schedule.bin"

if { [ -z "$fork_step" ] || [ "$fork_step" = "0" ]; } && [ "$strategy" = "starve" ]; then
  cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":10,"tid":"T2","kind":"MEM_READ","op":"read","loc":"race.py:20","res":"counter","detail":""}
{"step":2,"t":20,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"race.py:10","res":"counter","detail":""}
EOF
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":2,"virtualTimeNs":20,"failure":{"kind":"assertion_error","message":"AssertionError: race failed","step":2,"thread":"T2","location":{"file":"race.py","line":20,"function":"test_race"},"deadlock":null,"divergence":null}}
EOF
  exit 1
elif [ "$fork_step" = "1" ] && [ "$strategy" = "conflict" ]; then
  cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":10,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"race.py:10","res":"counter","detail":""}
{"step":2,"t":20,"tid":"T2","kind":"MEM_READ","op":"read","loc":"race.py:20","res":"counter","detail":""}
EOF
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":2,"virtualTimeNs":20,"failure":{"kind":"assertion_error","message":"AssertionError: race failed","step":2,"thread":"T2","location":{"file":"race.py","line":20,"function":"test_race"},"deadlock":null,"divergence":null}}
EOF
  exit 1
else
  cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":10,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"race.py:10","res":"counter","detail":""}
{"step":2,"t":20,"tid":"T2","kind":"MEM_READ","op":"read","loc":"race.py:20","res":"counter","detail":""}
EOF
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":2,"virtualTimeNs":20,"failure":null}
EOF
  exit 0
fi
"#,
    )
    .unwrap();
    let mut perms = fs::metadata(&mock_search).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&mock_search, perms).unwrap();

    let ex_out = Command::new(rewind_bin())
        .args([
            "check",
            "--runtime",
            "python",
            "--python",
        ])
        .arg(&mock_search)
        .args([
            "--strategy",
            "exhaustive",
            "--max-preemptions",
            "1",
            "--seeds",
            "6",
            "--no-analyze",
            "--",
            "race.py::test_race",
        ])
        .current_dir(proj.path())
        .output()
        .unwrap();
    assert_eq!(ex_out.status.code(), Some(1));
    let ex_txt = String::from_utf8_lossy(&ex_out.stdout);
    assert!(ex_txt.contains("exhaustive: max_preemptions=1"), "ex_txt={ex_txt}");
    assert!(ex_txt.contains("pruned_preemption_bound="), "ex_txt={ex_txt}");
    assert!(ex_txt.contains("clustering: 1 distinct bugs across"), "ex_txt={ex_txt}");
    assert!(ex_txt.contains("next: rewind confirm "), "ex_txt={ex_txt}");
    assert!(ex_txt.contains("next: rewind cluster"), "ex_txt={ex_txt}");

    let gd_out = Command::new(rewind_bin())
        .args([
            "check",
            "--runtime",
            "python",
            "--python",
        ])
        .arg(&mock_search)
        .args([
            "--strategy",
            "guided",
            "--seeds",
            "8",
            "--no-analyze",
            "--json",
            "--",
            "race.py::test_race",
        ])
        .current_dir(proj.path())
        .output()
        .unwrap();
    assert_eq!(gd_out.status.code(), Some(1));
    let gd_json: Value = serde_json::from_slice(&gd_out.stdout).unwrap();
    assert!(gd_json["guided"]["uniqueEdges"].as_u64().unwrap() >= 1);
    assert!(gd_json["guided"]["corpusSize"].as_u64().unwrap() >= 1);
    assert_eq!(gd_json["clustering"]["distinctBugs"], 1);
    let gd_next = gd_json["next"].as_array().unwrap();
    assert!(gd_next.iter().any(|v| v.as_str().unwrap().starts_with("rewind confirm ")));
    assert!(gd_next.iter().any(|v| v.as_str().unwrap() == "rewind cluster"));

    // 2. confirm on a seeded parent run with candidate race
    let store = RunStore::new(proj.path().join(".rewind-rt/runs"));
    let (conf_id, conf_dir) = store.allocate_run_dir("conf1234").unwrap();
    Schedule::new(
        0,
        vec![
            ScheduleStep { thread_id: 1, kind: DecisionKind::Run, clock_advance_ns: None },
            ScheduleStep { thread_id: 2, kind: DecisionKind::Run, clock_advance_ns: None },
        ],
    )
    .write_to_file(&conf_dir.join("schedule.bin"))
    .unwrap();
    let conf_evs = serialize_events(&[
        CanonicalEvent {
            step: 0, t: 0, tid: "T0".to_string(), kind: EventKind::RunStart,
            op: "start".to_string(), loc: String::new(), res: String::new(), detail: String::new(),
        },
        CanonicalEvent {
            step: 1, t: 10, tid: "T1".to_string(), kind: EventKind::MemWrite,
            op: "write".to_string(), loc: "race.py:10".to_string(), res: "counter".to_string(), detail: String::new(),
        },
        CanonicalEvent {
            step: 2, t: 20, tid: "T2".to_string(), kind: EventKind::MemRead,
            op: "read".to_string(), loc: "race.py:20".to_string(), res: "counter".to_string(), detail: String::new(),
        },
    ])
    .unwrap();
    fs::write(conf_dir.join("events.jsonl"), &conf_evs).unwrap();
    store
        .write_run_record(
            &conf_dir,
            &RunRecord {
                format_version: 1,
                run_id: conf_id.clone(),
                runtime: RuntimeKind::Python,
                runtime_version: "3.12.0".to_string(),
                target: "race.py::test_race".to_string(),
                command: vec![mock_search.to_string_lossy().into_owned()],
                inputs_hash: "sha256:00".to_string(),
                strategy: StrategyKind::Pct,
                seed: 0,
                depth: 3,
                max_steps: 100,
                timeout_virtual_ns: 1_000_000_000,
                parent_run_id: None,
                fork_from_step: None,
                status: RunStatus::Pass,
                exit_code: 0,
                steps: 2,
                virtual_time_ns: 20,
                event_count: 3,
                event_hash: compute_event_hash(&conf_evs),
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
                perturbations: Default::default(),
            },
        )
        .unwrap();

    let conf_out = Command::new(rewind_bin())
        .args(["confirm", &conf_id, "--attempts", "4", "--python"])
        .arg(&mock_search)
        .arg("--json")
        .current_dir(proj.path())
        .output()
        .unwrap();
    assert_eq!(conf_out.status.code(), Some(1));
    let conf_json: Value = serde_json::from_slice(&conf_out.stdout).unwrap();
    assert_eq!(conf_json["confirmedCount"], 1);

    // 3. sleep-sweep
    let mock_sleep = proj.path().join("mock_sleep.sh");
    fs::write(
        &mock_sleep,
        r#"#!/bin/sh
if [ "$1" = "-c" ]; then
  echo "3.12.0"
  echo "1"
  exit 0
fi
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":10,"tid":"T0","kind":"SLEEP","op":"time.sleep","loc":"timing.py:12","res":"","detail":"delta_ns=5000000"}
EOF
printf "RWND\001\000\000\000\000\000\000\000\000\000\000\000\001\000" > "$run_dir/schedule.bin"
if [ "$REWIND_SLEEP_SCALE" = "0x" ]; then
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":10,"failure":{"kind":"assertion_error","message":"sleep skipped race","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}
EOF
  exit 1
else
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":10,"failure":null}
EOF
  exit 0
fi
"#,
    )
    .unwrap();
    let mut perms = fs::metadata(&mock_sleep).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&mock_sleep, perms).unwrap();

    let ss_out = Command::new(rewind_bin())
        .args(["sleep-sweep", "--runtime", "python", "--python"])
        .arg(&mock_sleep)
        .args(["--json", "--", "timing.py::test_wait"])
        .current_dir(proj.path())
        .output()
        .unwrap();
    assert_eq!(ss_out.status.code(), Some(1));
    let ss_json: Value = serde_json::from_slice(&ss_out.stdout).unwrap();
    assert_eq!(ss_json["flippingSites"].as_array().unwrap().len(), 1);
    assert_eq!(ss_json["flippingSites"][0]["loc"], "timing.py:12");

    // 4. bisect-time
    let mock_time = proj.path().join("mock_time.sh");
    fs::write(
        &mock_time,
        r#"#!/bin/sh
if [ "$1" = "-c" ]; then
  echo "3.12.0"
  echo "1"
  exit 0
fi
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
EOF
epoch_ms="${REWIND_CLOCK_EPOCH_MS:-0}"
if [ "$epoch_ms" -ge 1750000000000 ]; then
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{"kind":"assertion_error","message":"expired cert","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}
EOF
  exit 1
else
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}
EOF
  exit 0
fi
"#,
    )
    .unwrap();
    let mut perms = fs::metadata(&mock_time).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&mock_time, perms).unwrap();

    let bt_out = Command::new(rewind_bin())
        .args([
            "bisect-time",
            "--from-epoch",
            "2024-01-01",
            "--to-epoch",
            "2026-01-01",
            "--tolerance-ms",
            "86400000",
            "--runtime",
            "python",
            "--python",
        ])
        .arg(&mock_time)
        .args(["--json", "--", "cert.py::test_expiry"])
        .current_dir(proj.path())
        .output()
        .unwrap();
    assert_eq!(bt_out.status.code(), Some(1));
    let bt_json: Value = serde_json::from_slice(&bt_out.stdout).unwrap();
    assert_eq!(bt_json["transitionFound"], true);
    assert!(bt_json["firstFailEpochMs"].as_i64().unwrap() >= 1_750_000_000_000);

    // 5. sweep-env
    let mock_env = proj.path().join("mock_env.sh");
    fs::write(
        &mock_env,
        r#"#!/bin/sh
if [ "$1" = "-c" ]; then
  echo "3.12.0"
  echo "1"
  exit 0
fi
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
EOF
if [ "$LC_ALL" = "tr_TR.UTF-8" ]; then
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{"kind":"assertion_error","message":"Turkish-I case fold failure","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}
EOF
  exit 1
else
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}
EOF
  exit 0
fi
"#,
    )
    .unwrap();
    let mut perms = fs::metadata(&mock_env).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&mock_env, perms).unwrap();

    let se_out = Command::new(rewind_bin())
        .args(["sweep-env", "--all-factors", "--runtime", "python", "--python"])
        .arg(&mock_env)
        .args(["--json", "--", "locale.py::test_upper"])
        .current_dir(proj.path())
        .output()
        .unwrap();
    assert_eq!(se_out.status.code(), Some(1));
    let se_json: Value = serde_json::from_slice(&se_out.stdout).unwrap();
    assert!(se_json["flippingFactors"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["value"] == "tr_TR.UTF-8"));
}

fn seed_python_fail_run(
    store: &RunStore,
    tag: &str,
    python_path: &std::path::Path,
    target: &str,
    steps: u64,
    events: &[CanonicalEvent],
    schedule: Option<&Schedule>,
    replayable: Option<bool>,
    perturbations: PerturbationConfig,
    failure_msg: &str,
) -> String {
    let (run_id, run_dir) = store.allocate_run_dir(tag).unwrap();
    if let Some(sched) = schedule {
        sched.write_to_file(&run_dir.join("schedule.bin")).unwrap();
    }
    let ev_bytes = serialize_events(events).unwrap();
    fs::write(run_dir.join("events.jsonl"), &ev_bytes).unwrap();
    store
        .write_run_record(
            &run_dir,
            &RunRecord {
                format_version: 1,
                run_id: run_id.clone(),
                runtime: RuntimeKind::Python,
                runtime_version: "3.12.0".to_string(),
                target: target.to_string(),
                command: vec![python_path.to_string_lossy().into_owned()],
                inputs_hash: "sha256:00".to_string(),
                strategy: StrategyKind::Pct,
                seed: 0,
                depth: 3,
                max_steps: 100,
                timeout_virtual_ns: 1_000_000_000,
                parent_run_id: None,
                fork_from_step: None,
                status: RunStatus::Fail,
                exit_code: 1,
                steps,
                virtual_time_ns: steps * 10,
                event_count: events.len() as u64,
                event_hash: compute_event_hash(&ev_bytes),
                failure: Some(FailureInfo {
                    kind: "assertion_error".to_string(),
                    message: failure_msg.to_string(),
                    step: Some(steps),
                    thread: Some("T0".to_string()),
                    location: None,
                    deadlock: None,
                    divergence: None,
                }),
                started_at_utc: "2026-12-10T00:00:00Z".to_string(),
                duration_ms: 1,
                detect_external_io: false,
                fail_on_external_io: false,
                fault_inject: Vec::new(),
                granularity: "full".to_string(),
                virtual_cpus: DEFAULT_VIRTUAL_CPUS,
                timezone: DEFAULT_TIMEZONE.to_string(),
                locale: DEFAULT_LOCALE.to_string(),
                replayable,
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
                perturbations,
            },
        )
        .unwrap();
    run_id
}

#[cfg(unix)]
#[test]
fn prove_schedule_knife_edge_and_verify_fixed_cli_e2e() {
    use std::os::unix::fs::PermissionsExt;

    let proj = tempdir().unwrap();
    let fixed_marker = proj.path().join("fixed_marker");
    let mock_py = proj.path().join("mock_py.sh");
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = "-c" ]; then
  echo "3.12.0"
  echo "1"
  exit 0
fi
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
mode=$(sed -n 's/.*"mode": *"\([^"]*\)".*/\1/p' "$cfg")
forced_step=$(sed -n 's/.*"forcedStep": *\([0-9]*\).*/\1/p' "$cfg")
forced_tid=$(sed -n 's/.*"forcedTid": *\([0-9]*\).*/\1/p' "$cfg")
record_bp=$(sed -n 's/.*"recordBranchPoints": *\([a-z]*\).*/\1/p' "$cfg")
parent_events=$(sed -n 's/.*"parentEventsPath": *"\([^"]*\)".*/\1/p' "$cfg")
parent_sched=$(sed -n 's/.*"parentSchedulePath": *"\([^"]*\)".*/\1/p' "$cfg")

write_pass_events() {{
  cat > "$run_dir/events.jsonl" <<'EOF'
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}}
{{"step":1,"t":10,"tid":"T0","kind":"THREAD_CREATE","op":"thread.start","loc":"race.py:5","res":"T1","detail":""}}
{{"step":2,"t":20,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"race.py:10","res":"counter","detail":""}}
{{"step":3,"t":30,"tid":"T0","kind":"MEM_READ","op":"read","loc":"race.py:20","res":"counter","detail":""}}
{{"step":4,"t":40,"tid":"T0","kind":"STEP","op":"assert","loc":"race.py:30","res":"","detail":""}}
EOF
}}

write_fail_events() {{
  cat > "$run_dir/events.jsonl" <<'EOF'
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}}
{{"step":1,"t":10,"tid":"T0","kind":"THREAD_CREATE","op":"thread.start","loc":"race.py:5","res":"T1","detail":""}}
{{"step":2,"t":20,"tid":"T0","kind":"MEM_READ","op":"read","loc":"race.py:20","res":"counter","detail":""}}
{{"step":3,"t":30,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"race.py:10","res":"counter","detail":""}}
{{"step":4,"t":40,"tid":"T0","kind":"STEP","op":"assert","loc":"race.py:30","res":"","detail":""}}
EOF
}}

if [ -n "$parent_sched" ] && [ -f "$parent_sched" ]; then
  cp "$parent_sched" "$run_dir/schedule.bin"
else
  printf "RWND\001\000\000\000\000\000\000\000\000\000\000\000\000\000\000\000\001\000\000\000" > "$run_dir/schedule.bin"
fi

if [ -f "{marker}" ]; then
  # Fixed code still has the decision at step 2 with T0 and T1 enabled; both orders pass.
  # Like a real worker: schedule record index 1 is the thread run at decision 2, the manifest is
  # complete, and forcedTid at step 2 is honoured.
  if [ "$mode" = "replay" ] && [ -n "$parent_events" ] && [ -f "$parent_events" ]; then
    cp "$parent_events" "$run_dir/events.jsonl"
    if grep -q '"step":2,"t":20,"tid":"T1"' "$parent_events"; then chosen=1; else chosen=0; fi
  elif [ "$forced_step" = "2" ] && [ "$forced_tid" = "1" ]; then
    chosen=1
    write_pass_events
    printf "RWND\001\000\000\000\000\000\000\000\000\000\000\000\000\000\001\000\000\000\000\000" > "$run_dir/schedule.bin"
  else
    chosen=0
    write_fail_events
    printf "RWND\001\000\000\000\000\000\000\000\000\000\000\000\000\000\000\000\001\000\000\000" > "$run_dir/schedule.bin"
  fi
  if [ "$record_bp" = "true" ]; then
    echo "{{\"schemaVersion\":\"rewind-branch-points/v1\",\"totalBranchPoints\":1,\"truncated\":false,\"branchPoints\":[{{\"step\":2,\"chosenTid\":$chosen,\"alternatives\":[$((1 - chosen))],\"loc\":\"race.py:5\",\"op\":\"thread.start\"}}]}}" > "$run_dir/branch_points.json"
  fi
  cat > "$run_dir/.worker_result.json" <<'EOF'
{{"status":"pass","exitCode":0,"steps":4,"virtualTimeNs":40,"failure":null}}
EOF
  exit 0
fi

if [ "$mode" = "replay" ] && [ -n "$parent_events" ] && [ -f "$parent_events" ]; then
  cp "$parent_events" "$run_dir/events.jsonl"
  if [ "$record_bp" = "true" ]; then
    cat > "$run_dir/branch_points.json" <<'EOF'
{{"schemaVersion":"rewind-branch-points/v1","points":[{{"step":2,"chosenTid":0,"alternatives":[1],"loc":"race.py:20","op":"read"}}]}}
EOF
  fi
  if grep -q '"step":2,"t":20,"tid":"T1"' "$parent_events"; then
    cat > "$run_dir/.worker_result.json" <<'EOF'
{{"status":"pass","exitCode":0,"steps":4,"virtualTimeNs":40,"failure":null}}
EOF
    exit 0
  else
    cat > "$run_dir/.worker_result.json" <<'EOF'
{{"status":"fail","exitCode":1,"steps":4,"virtualTimeNs":40,"failure":{{"kind":"assertion_error","message":"AssertionError: race failed","step":4,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}
EOF
    exit 1
  fi
fi

if [ "$forced_step" = "2" ] && [ "$forced_tid" = "1" ]; then
  write_pass_events
  # Like a real worker, record T1 as the thread scheduled at decision 2 (record index 1).
  # header: magic, version 1, flags 0, seed 0; records (tid, kind): (0,0) (1,0) (0,0) (0,0)
  printf "RWND\001\000\000\000" > "$run_dir/schedule.bin"
  printf "\000\000\000\000\000\000\000\000" >> "$run_dir/schedule.bin"
  printf "\000\000\001\000\000\000\000\000" >> "$run_dir/schedule.bin"
  cat > "$run_dir/.worker_result.json" <<'EOF'
{{"status":"pass","exitCode":0,"steps":4,"virtualTimeNs":40,"failure":null}}
EOF
  exit 0
else
  write_fail_events
  cat > "$run_dir/.worker_result.json" <<'EOF'
{{"status":"fail","exitCode":1,"steps":4,"virtualTimeNs":40,"failure":{{"kind":"assertion_error","message":"AssertionError: race failed","step":4,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}
EOF
  exit 1
fi
"#,
        marker = fixed_marker.display()
    );
    fs::write(&mock_py, script).unwrap();
    let mut perms = fs::metadata(&mock_py).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&mock_py, perms).unwrap();

    let store = RunStore::new(proj.path().join(".rewind-rt/runs"));
    let fail_events = vec![
        CanonicalEvent {
            step: 0,
            t: 0,
            tid: "T0".into(),
            kind: EventKind::RunStart,
            op: "start".into(),
            loc: String::new(),
            res: String::new(),
            detail: String::new(),
        },
        CanonicalEvent {
            step: 1,
            t: 10,
            tid: "T0".into(),
            kind: EventKind::ThreadCreate,
            op: "thread.start".into(),
            loc: "race.py:5".into(),
            res: "T1".into(),
            detail: String::new(),
        },
        CanonicalEvent {
            step: 2,
            t: 20,
            tid: "T0".into(),
            kind: EventKind::MemRead,
            op: "read".into(),
            loc: "race.py:20".into(),
            res: "counter".into(),
            detail: String::new(),
        },
        CanonicalEvent {
            step: 3,
            t: 30,
            tid: "T1".into(),
            kind: EventKind::MemWrite,
            op: "write".into(),
            loc: "race.py:10".into(),
            res: "counter".into(),
            detail: String::new(),
        },
        CanonicalEvent {
            step: 4,
            t: 40,
            tid: "T0".into(),
            kind: EventKind::Step,
            op: "assert".into(),
            loc: "race.py:30".into(),
            res: String::new(),
            detail: String::new(),
        },
    ];
    let fail_sched = Schedule::new(
        0,
        vec![
            ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
            ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
            ScheduleStep { thread_id: 1, kind: DecisionKind::Run, clock_advance_ns: None },
            ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
        ],
    );
    let fail_run_id = seed_python_fail_run(
        &store,
        "schedfail",
        &mock_py,
        "race.py::test_race",
        4,
        &fail_events,
        Some(&fail_sched),
        Some(true),
        PerturbationConfig::default(),
        "AssertionError: race failed",
    );

    let out_json = Command::new(rewind_bin())
        .args(["prove", &fail_run_id, "--runtime", "python", "--python"])
        .arg(&mock_py)
        .arg("--json")
        .current_dir(proj.path())
        .output()
        .unwrap();
    assert_eq!(
        out_json.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out_json.stderr)
    );
    let proof_json: Value = serde_json::from_slice(&out_json.stdout).unwrap();
    assert_eq!(proof_json["verdict"], "PROVEN_CAUSAL");
    assert_eq!(proof_json["schemaVersion"], "rewind-proof/v1");
    assert_eq!(proof_json["minimalDiffSize"], 1);
    assert_eq!(proof_json["commonPrefixSteps"], 2);
    assert_eq!(proof_json["necessityProven"], true);
    assert_eq!(proof_json["sufficiencyProven"], true);
    assert_eq!(proof_json["verification"]["passReplayedIdentical"], true);
    assert_eq!(proof_json["verification"]["failReplayedIdentical"], true);
    assert_eq!(proof_json["verification"]["prefixIdentical"], true);
    assert!(proof_json["flippedOrder"].is_object());
    assert!(!proof_json["next"].as_array().unwrap().is_empty());

    let proof_file = store.root().join(&fail_run_id).join("proof.json");
    assert!(proof_file.is_file());

    // Human output check
    let out_human = Command::new(rewind_bin())
        .args(["prove", &fail_run_id, "--runtime", "python", "--python"])
        .arg(&mock_py)
        .current_dir(proj.path())
        .output()
        .unwrap();
    assert_eq!(out_human.status.code(), Some(0));
    let human_txt = String::from_utf8_lossy(&out_human.stdout);
    assert!(human_txt.contains("PROVEN_CAUSAL"), "human_txt={human_txt}");
    assert!(human_txt.contains("next:"), "human_txt={human_txt}");

    // Verify before fix -> exit 1, PROVEN_CAUSAL
    let verify_before = Command::new(rewind_bin())
        .args(["prove", "--verify"])
        .arg(&proof_file)
        .args(["--runtime", "python", "--python"])
        .arg(&mock_py)
        .arg("--json")
        .current_dir(proj.path())
        .output()
        .unwrap();
    assert_eq!(verify_before.status.code(), Some(1));
    let vb_json: Value = serde_json::from_slice(&verify_before.stdout).unwrap();
    assert_eq!(vb_json["verdict"], "PROVEN_CAUSAL");

    // Apply fix marker and verify -> exit 0, FIXED
    fs::write(&fixed_marker, b"fixed\n").unwrap();
    let verify_after = Command::new(rewind_bin())
        .args(["prove", "--verify"])
        .arg(&proof_file)
        .args(["--runtime", "python", "--python"])
        .arg(&mock_py)
        .arg("--json")
        .current_dir(proj.path())
        .output()
        .unwrap();
    assert_eq!(verify_after.status.code(), Some(0));
    let va_json: Value = serde_json::from_slice(&verify_after.stdout).unwrap();
    assert_eq!(va_json["verdict"], "FIXED");
}

#[cfg(unix)]
#[test]
fn prove_inconclusive_on_non_replayable_and_perturbation_cli_e2e() {
    use std::os::unix::fs::PermissionsExt;

    let proj = tempdir().unwrap();
    let mock_pert = proj.path().join("mock_pert.sh");
    fs::write(
        &mock_pert,
        r#"#!/bin/sh
if [ "$1" = "-c" ]; then
  echo "3.12.0"
  echo "1"
  exit 0
fi
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
mode=$(sed -n 's/.*"mode": *"\([^"]*\)".*/\1/p' "$cfg")
clock_chaos=$(sed -n 's/.*"clockChaos": *\([a-z]*\).*/\1/p' "$cfg")
parent_events=$(sed -n 's/.*"parentEventsPath": *"\([^"]*\)".*/\1/p' "$cfg")
parent_sched=$(sed -n 's/.*"parentSchedulePath": *"\([^"]*\)".*/\1/p' "$cfg")

if [ -n "$parent_sched" ] && [ -f "$parent_sched" ]; then
  cp "$parent_sched" "$run_dir/schedule.bin"
else
  printf "RWND\001\000\000\000\000\000\000\000\000\000\000\000\000\000" > "$run_dir/schedule.bin"
fi

if [ "$mode" = "replay" ] && [ -n "$parent_events" ] && [ -f "$parent_events" ]; then
  cp "$parent_events" "$run_dir/events.jsonl"
else
  if [ "$clock_chaos" = "true" ]; then
    cat > "$run_dir/events.jsonl" <<'EOF'
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":99,"tid":"T0","kind":"STEP","op":"clock.skew","loc":"timer.py:10","res":"","detail":"chaos=true"}
EOF
  else
    cat > "$run_dir/events.jsonl" <<'EOF'
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":10,"tid":"T0","kind":"STEP","op":"clock.ok","loc":"timer.py:10","res":"","detail":"chaos=false"}
EOF
  fi
fi

if [ "$clock_chaos" = "true" ]; then
  cat > "$run_dir/.worker_result.json" <<'EOF'
{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":99,"failure":{"kind":"assertion_error","message":"clock chaos failure","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}
EOF
  exit 1
else
  cat > "$run_dir/.worker_result.json" <<'EOF'
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":10,"failure":null}
EOF
  exit 0
fi
"#,
    )
    .unwrap();
    let mut perms = fs::metadata(&mock_pert).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&mock_pert, perms).unwrap();

    let store = RunStore::new(proj.path().join(".rewind-rt/runs"));
    let base_events = vec![
        CanonicalEvent {
            step: 0,
            t: 0,
            tid: "T0".into(),
            kind: EventKind::RunStart,
            op: "start".into(),
            loc: String::new(),
            res: String::new(),
            detail: String::new(),
        },
        CanonicalEvent {
            step: 1,
            t: 99,
            tid: "T0".into(),
            kind: EventKind::Step,
            op: "clock.skew".into(),
            loc: "timer.py:10".into(),
            res: String::new(),
            detail: "chaos=true".into(),
        },
    ];
    let sched = Schedule::new(
        0,
        vec![ScheduleStep {
            thread_id: 0,
            kind: DecisionKind::Run,
            clock_advance_ns: None,
        }],
    );

    let non_rep_id = seed_python_fail_run(
        &store,
        "nonrep",
        &mock_pert,
        "timer.py::test_clock",
        1,
        &base_events,
        Some(&sched),
        Some(false),
        PerturbationConfig::default(),
        "unmanaged error",
    );
    let inc_out = Command::new(rewind_bin())
        .args(["prove", &non_rep_id, "--runtime", "python", "--python"])
        .arg(&mock_pert)
        .arg("--json")
        .current_dir(proj.path())
        .output()
        .unwrap();
    assert_eq!(inc_out.status.code(), Some(1));
    let inc_json: Value = serde_json::from_slice(&inc_out.stdout).unwrap();
    assert_eq!(inc_json["verdict"], "INCONCLUSIVE");

    let pert_id = seed_python_fail_run(
        &store,
        "pertfail",
        &mock_pert,
        "timer.py::test_clock",
        1,
        &base_events,
        Some(&sched),
        Some(true),
        PerturbationConfig {
            clock_chaos: true,
            listdir_shuffle: true,
            ..Default::default()
        },
        "clock chaos failure",
    );
    let pert_out = Command::new(rewind_bin())
        .args([
            "prove",
            &pert_id,
            "--mode",
            "perturbation",
            "--runtime",
            "python",
            "--python",
        ])
        .arg(&mock_pert)
        .arg("--json")
        .current_dir(proj.path())
        .output()
        .unwrap();
    assert_eq!(
        pert_out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&pert_out.stderr)
    );
    let pert_json: Value = serde_json::from_slice(&pert_out.stdout).unwrap();
    assert_eq!(pert_json["verdict"], "PROVEN_PERTURBATION_CAUSAL");
    assert_eq!(pert_json["minimalDiffSize"], 1);
    assert_eq!(pert_json["factor"]["name"], "clockChaos");
}

#[cfg(unix)]
#[test]
fn prove_build_adjacent_swap_and_verify_fixed_cli_e2e() {
    use std::os::unix::fs::PermissionsExt;

    let proj = tempdir().unwrap();
    fs::create_dir_all(proj.path().join("build")).unwrap();
    let fixed_marker = proj.path().join("fixed_marker");
    let gradlew = proj.path().join("gradlew");
    let script = format!(
        r#"#!/usr/bin/env bash
set -euo pipefail
if [ -f "{marker}" ]; then
  exit 0
fi
order=""
for arg in "$@"; do
  case "$arg" in
    -Prewind.taskOrder=*) order="${{arg#-Prewind.taskOrder=}}" ;;
  esac
done
if [[ "$order" == *":b"*":a"* ]]; then
  echo "Task :b missing output of :a" >&2
  exit 1
fi
exit 0
"#,
        marker = fixed_marker.display()
    );
    fs::write(&gradlew, script).unwrap();
    let mut perms = fs::metadata(&gradlew).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&gradlew, perms).unwrap();

    let pb_out = Command::new(rewind_bin())
        .args(["prove-build", "--dir"])
        .arg(proj.path())
        .args([
            "--passing-order",
            ":a,:b,:c",
            "--failing-order",
            ":c,:b,:a",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(
        pb_out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&pb_out.stderr)
    );
    let pb_json: Value = serde_json::from_slice(&pb_out.stdout).unwrap();
    assert_eq!(pb_json["verdict"], "PROVEN_BUILD_CAUSAL");
    assert_eq!(pb_json["minimalDiffSize"], 1);
    assert_eq!(pb_json["buildEvidence"]["swappedPair"], json!([":a", ":b"]));
    assert!(pb_json["buildEvidence"]["kotlinFix"]
        .as_str()
        .unwrap()
        .contains("mustRunAfter"));

    let proof_path = proj.path().join("build/reports/rewind/proof.json");
    assert!(proof_path.is_file());

    fs::write(&fixed_marker, b"fixed\n").unwrap();
    let verify_out = Command::new(rewind_bin())
        .args(["prove", "--verify"])
        .arg(&proof_path)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(
        verify_out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&verify_out.stderr)
    );
    let v_json: Value = serde_json::from_slice(&verify_out.stdout).unwrap();
    assert_eq!(v_json["verdict"], "FIXED");
    assert!(
        proof_path.is_file(),
        "rewind prove --verify must preserve and restore build/reports/rewind/proof.json"
    );
}

#[cfg(unix)]
#[test]
fn triage_and_harness_error_and_zero_step_cli_e2e() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempdir().unwrap();

    // 1. `rewind triage --help`
    let help_out = Command::new(rewind_bin())
        .args(["triage", "--help"])
        .output()
        .unwrap();
    assert_eq!(help_out.status.code(), Some(0));
    let help_txt = String::from_utf8_lossy(&help_out.stdout);
    assert!(help_txt.contains("Intent & Outcome:"));
    assert!(help_txt.contains("How It Works:"));
    assert!(help_txt.contains("Examples:"));

    // 2. `rewind triage --log ... --json` -> infrastructure
    let log_path = dir.path().join("ci.log");
    fs::write(
        &log_path,
        "urllib.error.URLError: <urlopen error [Errno 61] Connection refused>\n",
    )
    .unwrap();
    let log_out = Command::new(rewind_bin())
        .args(["triage", "--log"])
        .arg(&log_path)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(log_out.status.code(), Some(0));
    let log_json: Value = serde_json::from_slice(&log_out.stdout).unwrap();
    assert_eq!(log_json["category"], "infrastructure");
    assert!(!log_json["next"].as_array().unwrap().is_empty());

    // 3. `rewind triage` live order-dependency detection with mock python
    let order_py = dir.path().join("mock_order_py.sh");
    fs::write(
        &order_py,
        r#"#!/bin/sh
if [ "$1" = "-c" ]; then
  echo "3.12.0"
  echo "1"
  exit 0
fi
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
target=$(sed -n 's/.*"target": *"\([^"]*\)".*/\1/p' "$cfg")
if echo "$target" | grep -q "suite.py"; then
  cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":0,"tid":"T0","kind":"STEP","op":"line","loc":"suite.py:10","res":"","detail":""}
EOF
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":10,"failure":{"kind":"assertion","message":"polluted state","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}
EOF
  exit 1
else
  cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":0,"tid":"T0","kind":"STEP","op":"line","loc":"isolated.py:5","res":"","detail":""}
EOF
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":10,"failure":null}
EOF
  exit 0
fi
"#,
    )
    .unwrap();
    let mut perms = fs::metadata(&order_py).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&order_py, perms).unwrap();

    let order_proj = dir.path().join("order_proj");
    fs::create_dir_all(&order_proj).unwrap();
    let order_out = Command::new(rewind_bin())
        .args([
            "triage",
            "--runtime",
            "python",
            "--python",
        ])
        .arg(&order_py)
        .args([
            "--suite",
            "suite.py",
            "--json",
            "--",
            "isolated.py::test_x",
        ])
        .current_dir(&order_proj)
        .output()
        .unwrap();
    assert_eq!(order_out.status.code(), Some(0));
    let order_json: Value = serde_json::from_slice(&order_out.stdout).unwrap();
    assert_eq!(order_json["category"], "order_dependency");
    assert_eq!(order_json["orderDependent"], true);
    assert!(order_json["next"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v.as_str().unwrap().starts_with("rewind bisect-order")));

    // 4. `rewind check` when worker crashes before `.worker_result.json` -> harness_error (never failed bug)
    let crash_py = dir.path().join("mock_crash_py.sh");
    fs::write(
        &crash_py,
        r#"#!/bin/sh
if [ "$1" = "-c" ]; then
  echo "3.12.0"
  echo "1"
  exit 0
fi
echo "ModuleNotFoundError: No module named 'rewindpy'" >&2
exit 1
"#,
    )
    .unwrap();
    let mut perms = fs::metadata(&crash_py).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&crash_py, perms).unwrap();

    let crash_proj = dir.path().join("crash_proj");
    fs::create_dir_all(&crash_proj).unwrap();
    let crash_out = Command::new(rewind_bin())
        .args([
            "check",
            "--runtime",
            "python",
            "--python",
        ])
        .arg(&crash_py)
        .args(["--seeds", "3", "--jobs", "1", "--json", "--", "t.py::test_x"])
        .current_dir(&crash_proj)
        .output()
        .unwrap();
    assert_eq!(crash_out.status.code(), Some(1));
    let crash_json: Value = serde_json::from_slice(&crash_out.stdout).unwrap();
    assert_eq!(crash_json["passed"], 0);
    assert_eq!(crash_json["failed"], 0);
    assert_eq!(crash_json["harnessErrors"], 1);
    assert!(!crash_json["next"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v.as_str().unwrap().contains("rewind prove")));

    // 5. `rewind check` with 0 steps across seeds -> distinctSchedules == 0, zeroStepRuns == 3
    let zero_py = dir.path().join("mock_zero_py.sh");
    fs::write(
        &zero_py,
        r#"#!/bin/sh
if [ "$1" = "-c" ]; then
  echo "3.12.0"
  echo "1"
  exit 0
fi
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
seed=$(sed -n 's/.*"seed": *\([0-9]*\).*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"seed=$seed"}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":0,"virtualTimeNs":0,"failure":null}
EOF
exit 0
"#,
    )
    .unwrap();
    let mut perms = fs::metadata(&zero_py).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&zero_py, perms).unwrap();

    let zero_proj = dir.path().join("zero_proj");
    fs::create_dir_all(&zero_proj).unwrap();
    let zero_out = Command::new(rewind_bin())
        .args(["check", "--runtime", "python", "--python"])
        .arg(&zero_py)
        .args(["--seeds", "3", "--jobs", "1", "--", "t.py::test_zero"])
        .current_dir(&zero_proj)
        .output()
        .unwrap();
    assert_eq!(zero_out.status.code(), Some(0));
    let zero_txt = String::from_utf8_lossy(&zero_out.stdout);
    assert!(
        zero_txt.contains("0 distinct schedules explored (0 scheduling steps recorded"),
        "zero_txt={zero_txt}"
    );
}

#[test]
fn why_no_repro_cli_supports_capsule_match_mismatch_and_seven_diagnostics() {
    let dir = tempdir().unwrap();
    let store_dir = dir.path().join("runs");
    let store = RunStore::new(store_dir.clone());

    let run_id = "wnr00001";
    let (_, run_dir) = store.allocate_run_dir(run_id).unwrap();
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
            t: 100,
            tid: "T0".to_string(),
            kind: EventKind::Step,
            op: "line".to_string(),
            loc: "app.py:12".to_string(),
            res: String::new(),
            detail: String::new(),
        },
    ];
    let serialized = serialize_events(&events).unwrap();
    fs::write(run_dir.join("events.jsonl"), &serialized).unwrap();
    let event_hash = compute_event_hash(&serialized);

    let rec = RunRecord {
        format_version: 1,
        run_id: run_id.to_string(),
        runtime: RuntimeKind::Jvm,
        runtime_version: "21".to_string(),
        target: "com.example.AppTest#testFlaky".to_string(),
        command: vec!["java".to_string()],
        inputs_hash: "sha256:cap1".to_string(),
        strategy: StrategyKind::Pct,
        seed: 0,
        depth: 3,
        max_steps: 100,
        timeout_virtual_ns: 1_000_000_000,
        parent_run_id: None,
        fork_from_step: None,
        status: RunStatus::Pass,
        exit_code: 0,
        steps: 1,
        virtual_time_ns: 100,
        event_count: 2,
        event_hash,
        failure: None,
        started_at_utc: "2026-12-10T00:00:00Z".to_string(),
        duration_ms: 5,
        detect_external_io: true,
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
        target_name: Some("com.example.AppTest#testFlaky".to_string()),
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
    store.write_run_record(&run_dir, &rec).unwrap();

    let match_capsule = dir.path().join("capsule_match.json");
    fs::write(
        &match_capsule,
        serde_json::to_string_pretty(&json!({
            "jdkVersion": "21",
            "classpathHash": "sha256:cap1",
            "os": std::env::consts::OS,
            "cpuCount": DEFAULT_VIRTUAL_CPUS,
        }))
        .unwrap(),
    )
    .unwrap();

    let match_out = Command::new(rewind_bin())
        .args(["why-no-repro", run_id, "--store"])
        .arg(&store_dir)
        .arg("--capsule")
        .arg(&match_capsule)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(match_out.status.code(), Some(0));
    let match_val: Value = serde_json::from_slice(&match_out.stdout).unwrap();
    assert_eq!(match_val["runId"], run_id);
    assert_eq!(match_val["environment"]["capsuleProvided"], true);
    assert_eq!(match_val["environment"]["matched"], true);
    assert!(match_val["environment"].get("mismatches").is_none());
    let diag_keys: Vec<&str> = match_val["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["key"].as_str().unwrap())
        .collect();
    assert_eq!(
        diag_keys,
        vec![
            "target_executed",
            "threads",
            "callbacks",
            "external_boundaries",
            "clock",
            "environment",
            "schedule_diversity",
        ]
    );
    assert!(!match_val["next"].as_array().unwrap().is_empty());

    let mismatch_capsule = dir.path().join("capsule_mismatch.json");
    fs::write(
        &mismatch_capsule,
        serde_json::to_string_pretty(&json!({
            "jdkVersion": "17",
            "classpathHash": "sha256:other",
            "os": "linux",
            "cpuCount": 32,
        }))
        .unwrap(),
    )
    .unwrap();

    let mismatch_out = Command::new(rewind_bin())
        .args(["why-no-repro", run_id, "--store"])
        .arg(&store_dir)
        .arg("--capsule")
        .arg(&mismatch_capsule)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(mismatch_out.status.code(), Some(0));
    let mismatch_val: Value = serde_json::from_slice(&mismatch_out.stdout).unwrap();
    assert_eq!(mismatch_val["environment"]["capsuleProvided"], true);
    assert_eq!(mismatch_val["environment"]["matched"], false);
    assert!(!mismatch_val["environment"]["mismatches"]
        .as_array()
        .unwrap()
        .is_empty());

    let human_out = Command::new(rewind_bin())
        .args(["why-no-repro", "--store"])
        .arg(&store_dir)
        .output()
        .unwrap();
    assert_eq!(human_out.status.code(), Some(0));
    let human_txt = String::from_utf8_lossy(&human_out.stdout);
    assert!(human_txt.contains("why-no-repro:"), "human_txt={human_txt}");
    assert!(human_txt.contains("[target_executed]"), "human_txt={human_txt}");
    assert!(human_txt.contains("[schedule_diversity]"), "human_txt={human_txt}");
    assert!(human_txt.contains("next: "), "human_txt={human_txt}");
}

#[test]
fn check_real_python_passing_and_empty_selection_surface_why_no_repro_and_target_not_reached() {
    let dir = tempdir().unwrap();
    let env_test_python = std::env::var("REWIND_TEST_PYTHON")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let example_proj = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/py-uv-project");
    let example_venv_python = example_proj.join(".venv/bin/python");

    let (py_proj, venv_python) = if env_test_python.is_none() && example_venv_python.is_file() {
        (example_proj, example_venv_python)
    } else {
        let proj = dir.path().join("py_proj");
        fs::create_dir_all(proj.join("tests")).unwrap();
        fs::write(
            proj.join("pyproject.toml"),
            "[project]\nname = \"py-uv-project\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(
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
        let py_bin = env_test_python
            .as_ref()
            .map(|raw| absolutize_path(PathBuf::from(raw)))
            .unwrap_or_else(|| PathBuf::from("python3"));
        (proj, py_bin)
    };
    if env_test_python.is_some() || venv_python.components().count() > 1 {
        assert!(
            venv_python.is_file(),
            "expected example venv python at {}",
            venv_python.display()
        );
    }

    let pass_store = dir.path().join("pass_runs");
    let empty_store = dir.path().join("empty_runs");

    // 1. Passing real Python test in human mode -> control footer.
    let pass_human = Command::new(rewind_bin())
        .args(["check", "--runtime", "python", "--python"])
        .arg(&venv_python)
        .arg("--store")
        .arg(&pass_store)
        .args([
            "--seeds",
            "2",
            "--jobs",
            "1",
            "--no-cache",
            "--",
            "tests/test_counter.py::test_counter_fixed",
        ])
        .current_dir(&py_proj)
        .env("REWIND_FORK_SERVER", "0")
        .env("REWIND_STDIN_SENTINEL", "0")
        .output()
        .unwrap();
    assert_eq!(
        pass_human.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&pass_human.stderr)
    );
    let pass_txt = String::from_utf8_lossy(&pass_human.stdout);
    assert!(pass_txt.contains("2 passed, 0 failed"), "pass_txt={pass_txt}");
    assert!(
        pass_txt.contains("control: target_executed="),
        "missing control footer in pass_txt:\n{pass_txt}"
    );
    assert!(
        pass_txt.contains("boundaries: external_io="),
        "missing boundaries footer in pass_txt:\n{pass_txt}"
    );

    // 2. Passing real Python test in JSON mode -> whyNoRepro + outcomeBreakdown.
    let pass_json_store = dir.path().join("pass_json_runs");
    let pass_json_out = Command::new(rewind_bin())
        .args(["check", "--runtime", "python", "--python"])
        .arg(&venv_python)
        .arg("--store")
        .arg(&pass_json_store)
        .args([
            "--seeds",
            "2",
            "--jobs",
            "1",
            "--no-cache",
            "--json",
            "--",
            "tests/test_counter.py::test_counter_fixed",
        ])
        .current_dir(&py_proj)
        .env("REWIND_FORK_SERVER", "0")
        .env("REWIND_STDIN_SENTINEL", "0")
        .output()
        .unwrap();
    assert_eq!(pass_json_out.status.code(), Some(0));
    let pass_val: Value = serde_json::from_slice(&pass_json_out.stdout).unwrap();
    assert_eq!(pass_val["passed"], 2);
    assert_eq!(pass_val["failed"], 0);
    assert_eq!(pass_val["validRuns"], 2);
    assert_eq!(pass_val["outcomeBreakdown"]["targetPass"], 2);
    assert_eq!(pass_val["outcomeBreakdown"]["targetNotReached"], 0);
    assert_eq!(pass_val["whyNoRepro"]["targetExecuted"]["status"], "yes");
    assert_eq!(
        pass_val["whyNoRepro"]["diagnostics"].as_array().unwrap().len(),
        7
    );

    // 3. Empty pytest selection `-k no_such_test_xyz` -> target_not_reached, validRuns == 0, non-zero exit, no confidenceBound95.
    let empty_out = Command::new(rewind_bin())
        .args(["check", "--runtime", "python", "--python"])
        .arg(&venv_python)
        .arg("--store")
        .arg(&empty_store)
        .args([
            "--seeds",
            "2",
            "--jobs",
            "1",
            "--no-cache",
            "--json",
            "--",
            "tests/test_counter.py",
            "-k",
            "no_such_test_xyz",
        ])
        .current_dir(&py_proj)
        .env("REWIND_FORK_SERVER", "0")
        .env("REWIND_STDIN_SENTINEL", "0")
        .output()
        .unwrap();
    assert_ne!(
        empty_out.status.code(),
        Some(0),
        "empty pytest selection must fail: stdout={}",
        String::from_utf8_lossy(&empty_out.stdout)
    );
    let empty_val: Value = serde_json::from_slice(&empty_out.stdout).unwrap();
    assert_eq!(empty_val["validRuns"], 0);
    assert_eq!(empty_val["outcomeBreakdown"]["targetNotReached"], 1);
    assert!(empty_val.get("confidenceBound95").is_none());
    assert_eq!(
        empty_val["whyNoRepro"]["targetExecuted"]["targetNotReachedRuns"],
        1
    );
}

#[test]
fn triage_cli_classifies_statistical_hypothesis_and_bind_collision_fixtures() {
    let dir = tempdir().unwrap();

    // 1. Statistical hypothesis offline log fixture.
    let stat_log = dir.path().join("stat.log");
    fs::write(
        &stat_log,
        "FAILED tests/test_mc.py::test_monte_carlo - AssertionError: Monte Carlo estimate outside tolerance (p-value=0.02)\n",
    )
    .unwrap();
    let stat_out = Command::new(rewind_bin())
        .args(["triage", "--log"])
        .arg(&stat_log)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(stat_out.status.code(), Some(0));
    let stat_val: Value = serde_json::from_slice(&stat_out.stdout).unwrap();
    assert_eq!(stat_val["category"], "statistical_hypothesis");
    assert_eq!(stat_val["recommendedVerifySeeds"], 0);
    let stat_next = stat_val["next"].as_array().unwrap();
    assert!(!stat_next.iter().any(|v| {
        let s = v.as_str().unwrap();
        s.contains("rewind check --seeds")
            || s.contains("rewind check --all-deterministic")
            || s.contains("rewind prove")
    }));

    // 2. bind_collision fixture stored as a run -> environment_failure.
    let store_dir = dir.path().join("runs");
    let store = RunStore::new(store_dir.clone());
    let run_id = "bind0001";
    let (_, run_dir) = store.allocate_run_dir(run_id).unwrap();
    let events = vec![CanonicalEvent {
        step: 0,
        t: 0,
        tid: "T0".to_string(),
        kind: EventKind::RunStart,
        op: "start".to_string(),
        loc: String::new(),
        res: String::new(),
        detail: String::new(),
    }];
    let serialized = serialize_events(&events).unwrap();
    fs::write(run_dir.join("events.jsonl"), &serialized).unwrap();
    let event_hash = compute_event_hash(&serialized);
    let rec = RunRecord {
        format_version: 1,
        run_id: run_id.to_string(),
        runtime: RuntimeKind::Jvm,
        runtime_version: "21".to_string(),
        target: "com.example.ServerTest#testBind".to_string(),
        command: vec!["java".to_string()],
        inputs_hash: "sha256:bind".to_string(),
        strategy: StrategyKind::Pct,
        seed: 0,
        depth: 3,
        max_steps: 100,
        timeout_virtual_ns: 1_000_000_000,
        parent_run_id: None,
        fork_from_step: None,
        status: RunStatus::Fail,
        exit_code: 1,
        steps: 1,
        virtual_time_ns: 10,
        event_count: 1,
        event_hash,
        failure: Some(FailureInfo {
            kind: "bind_collision".to_string(),
            message: "java.net.BindException: Address already in use".to_string(),
            step: Some(1),
            thread: Some("T0".to_string()),
            location: None,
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
        target_reached: Some(true),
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
    store.write_run_record(&run_dir, &rec).unwrap();

    let bind_out = Command::new(rewind_bin())
        .args(["triage", "--run-id", run_id, "--store"])
        .arg(&store_dir)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(bind_out.status.code(), Some(0));
    let bind_val: Value = serde_json::from_slice(&bind_out.stdout).unwrap();
    assert_eq!(bind_val["category"], "environment_failure");
    assert_eq!(bind_val["recommendedVerifySeeds"], 0);
    let bind_next = bind_val["next"].as_array().unwrap();
    assert!(!bind_next.iter().any(|v| {
        let s = v.as_str().unwrap();
        s.contains("--seeds") || s.contains("--all-deterministic") || s.contains("rewind prove")
    }));
}

#[test]
fn fault_spec_cli_extracts_from_trace_and_capsule_and_emits_next_pointer() {
    let dir = tempdir().unwrap();
    let trace_path = dir.path().join("trace.log");
    let capsule_path = dir.path().join("capsule-v1.json");
    let out_path = dir.path().join("fault-spec.json");

    fs::write(
        &trace_path,
        "java.net.http.HttpTimeoutException: request timed out after 750ms calling https://api.example.com/v1/orders\n",
    )
    .unwrap();
    fs::write(
        &capsule_path,
        serde_json::to_string_pretty(&json!({
            "schemaVersion": "rewind-capsule/v1",
            "createdAt": "2026-12-11T00:00:00Z",
            "host": { "os": "macOS" },
            "testRuns": [{
                "order": 0,
                "taskPath": ":test",
                "className": "com.example.OrderClientTest",
                "methodName": "testRetry",
                "displayName": "testRetry()",
                "outcome": "FAILED",
                "failureMessage": "HTTP/2 503 Service Unavailable"
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    let json_out = Command::new(rewind_bin())
        .args(["fault-spec", "--from-trace"])
        .arg(&trace_path)
        .arg("--from-capsule")
        .arg(&capsule_path)
        .arg("--out")
        .arg(&out_path)
        .arg("--json")
        .output()
        .unwrap();
    assert!(
        json_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&json_out.stderr)
    );
    let val: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(val["schemaVersion"], "rewind-fault-spec/v1");
    assert_eq!(val["outPath"], out_path.to_string_lossy().as_ref());
    assert_eq!(val["rules"].as_array().unwrap().len(), 2);
    let next = val["next"].as_array().unwrap();
    assert_eq!(next.len(), 1);
    let next_cmd = next[0].as_str().unwrap();
    assert!(next_cmd.starts_with("rewind check --fault-spec "), "next={next_cmd}");
    assert!(next_cmd.contains("fault-spec.json"), "next={next_cmd}");
    assert!(
        next_cmd.ends_with(" --runtime jvm --junit -- com.example.OrderClientTest#testRetry"),
        "next={next_cmd}"
    );
    let written: Value =
        serde_json::from_str(&fs::read_to_string(&out_path).unwrap()).unwrap();
    assert_eq!(written["schemaVersion"], "rewind-fault-spec/v1");
    assert_eq!(written["rules"].as_array().unwrap().len(), 2);

    // Also verify stdin (`--from-trace -`) in human-readable text mode without `--out`.
    let mut child = Command::new(rewind_bin())
        .args(["fault-spec", "--from-trace", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        let stdin = child.stdin.as_mut().unwrap();
        stdin
            .write_all(b"io.grpc.StatusRuntimeException: UNAVAILABLE: /pkg.Svc/Call\n")
            .unwrap();
    }
    let text_out = child.wait_with_output().unwrap();
    assert!(
        text_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&text_out.stderr)
    );
    let txt = String::from_utf8_lossy(&text_out.stdout);
    assert!(txt.contains("fault-spec: extracted 1 rule(s) (schemaVersion=rewind-fault-spec/v1)"), "txt={txt}");
    assert!(txt.contains("next: rewind check --fault-spec "), "txt={txt}");
    assert!(txt.contains("status_code:UNAVAILABLE"), "txt={txt}");
}

#[test]
fn where_cli_renders_connection_reuse_and_async_chains_in_text_and_json() {
    let proj = tempdir().unwrap();
    let store_dir = proj.path().join(".rewind/runs");
    let store = RunStore::new(store_dir.clone());
    let (run_id, run_dir) = store.allocate_run_dir("netasync").unwrap();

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
            t: 1_000_000,
            tid: "T0".to_string(),
            kind: EventKind::ExternalIo,
            op: "NET_CHECKOUT".to_string(),
            loc: "Pool.java:20".to_string(),
            res: "conn-1".to_string(),
            detail: "authority=api.example.com:8443 logical_port=8443 local_port=51234 new=true".to_string(),
        },
        CanonicalEvent {
            step: 2,
            t: 2_000_000,
            tid: "T0".to_string(),
            kind: EventKind::ExternalIo,
            op: "NET_RETURN".to_string(),
            loc: "Pool.java:25".to_string(),
            res: "conn-1".to_string(),
            detail: "authority=api.example.com:8443".to_string(),
        },
        CanonicalEvent {
            step: 3,
            t: 44_000_000,
            tid: "T1".to_string(),
            kind: EventKind::ExternalIo,
            op: "NET_CHECKOUT".to_string(),
            loc: "Pool.java:44".to_string(),
            res: "conn-1".to_string(),
            detail: "authority=api.example.com:8443 logical_port=8443 local_port=51234".to_string(),
        },
        CanonicalEvent {
            step: 4,
            t: 45_000_000,
            tid: "T0".to_string(),
            kind: EventKind::Step,
            op: "CF_REGISTER".to_string(),
            loc: "Service.java:20".to_string(),
            res: "cf#1".to_string(),
            detail: "op=thenApplyAsync".to_string(),
        },
        CanonicalEvent {
            step: 5,
            t: 46_000_000,
            tid: "T1".to_string(),
            kind: EventKind::Step,
            op: "CF_COMPLETE".to_string(),
            loc: "Service.java:30".to_string(),
            res: "cf#1".to_string(),
            detail: String::new(),
        },
        CanonicalEvent {
            step: 6,
            t: 47_000_000,
            tid: "T2".to_string(),
            kind: EventKind::SyncAcquire,
            op: "CF_CALLBACK_START".to_string(),
            loc: "Service.java:40".to_string(),
            res: "cf#1".to_string(),
            detail: String::new(),
        },
    ];
    let serialized = serialize_events(&events).unwrap();
    fs::write(run_dir.join("events.jsonl"), &serialized).unwrap();
    let rec = RunRecord {
        format_version: 1,
        run_id: run_id.clone(),
        runtime: RuntimeKind::Jvm,
        runtime_version: "21".to_string(),
        target: "com.example.NetAsyncTest#testFlow".to_string(),
        command: vec!["java".to_string()],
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
        steps: 6,
        virtual_time_ns: 47_000_000,
        event_count: events.len() as u64,
        event_hash: compute_event_hash(&serialized),
        failure: Some(FailureInfo {
            kind: "assertion_error".to_string(),
            message: "stale pooled conn".to_string(),
            step: Some(6),
            thread: Some("T2".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        }),
        started_at_utc: "2026-12-11T00:00:00Z".to_string(),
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
        target_reached: Some(true),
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
    store.write_run_record(&run_dir, &rec).unwrap();

    let text_out = Command::new(rewind_bin())
        .args(["where", &run_id, "--store"])
        .arg(&store_dir)
        .output()
        .unwrap();
    assert!(
        text_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&text_out.stderr)
    );
    let txt = String::from_utf8_lossy(&text_out.stdout);
    assert!(txt.contains("connections (1):"), "txt={txt}");
    assert!(txt.contains("conn-1: state=checked_out origin=reused (1x) authority=api.example.com:8443 logical_port=8443 local_port=51234 owner=T1 idle_age=42ms op=NET_CHECKOUT loc=Pool.java:44"), "txt={txt}");
    assert!(txt.contains("async chains (1):"), "txt={txt}");
    assert!(txt.contains("cf#1: state=running stage_op=thenApplyAsync registered=(loc=Service.java:20 thread=T0 step=4) completed=(loc=Service.java:30 thread=T1 step=5) executed=(loc=Service.java:40 thread=T2 step=6)"), "txt={txt}");

    let json_out = Command::new(rewind_bin())
        .args(["where", &run_id, "--store"])
        .arg(&store_dir)
        .arg("--json")
        .output()
        .unwrap();
    assert!(json_out.status.success());
    let val: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(val["connections"]["conn-1"]["reused"], true);
    assert_eq!(val["connections"]["conn-1"]["reuseCount"], 1);
    assert_eq!(val["connections"]["conn-1"]["idleAgeMs"], 42);
    assert_eq!(val["async_chains"]["cf#1"]["stageOp"], "thenApplyAsync");
    assert_eq!(val["async_chains"]["cf#1"]["registeredStep"], 4);
    assert_eq!(val["async_chains"]["cf#1"]["completedStep"], 5);
    assert_eq!(val["async_chains"]["cf#1"]["callbackStartStep"], 6);
    assert!(!val["next"].as_array().unwrap().is_empty());
}

#[test]
fn check_prove_and_bisect_time_help_expose_network_and_async_flags() {
    let check_help = Command::new(rewind_bin())
        .args(["check", "--help"])
        .output()
        .unwrap();
    assert!(check_help.status.success());
    let check_txt = String::from_utf8_lossy(&check_help.stdout);
    for flag in [
        "--unmanaged",
        "--executor-descriptors",
        "--queue-delay-max-ms",
        "--fault-spec",
        "--port-isolation",
        "--port-range-base",
        "--port-range-size",
        "--netns",
    ] {
        assert!(
            check_txt.contains(flag),
            "`rewind check --help` missing `{flag}`:\n{check_txt}"
        );
    }

    let prove_help = Command::new(rewind_bin())
        .args(["prove", "--help"])
        .output()
        .unwrap();
    assert!(prove_help.status.success());
    let prove_txt = String::from_utf8_lossy(&prove_help.stdout);
    for flag in [
        "--unmanaged",
        "--executor-descriptors",
        "--queue-delay-max-ms",
        "--fault-spec",
    ] {
        assert!(
            prove_txt.contains(flag),
            "`rewind prove --help` missing `{flag}`:\n{prove_txt}"
        );
    }

    let bisect_help = Command::new(rewind_bin())
        .args(["bisect-time", "--help"])
        .output()
        .unwrap();
    assert!(bisect_help.status.success());
    let bisect_txt = String::from_utf8_lossy(&bisect_help.stdout);
    for flag in [
        "--queue-delay",
        "--queue-delay-min-ms",
        "--queue-delay-max-ms",
    ] {
        assert!(
            bisect_txt.contains(flag),
            "`rewind bisect-time --help` missing `{flag}`:\n{bisect_txt}"
        );
    }

    let sweep_help = Command::new(rewind_bin())
        .args(["sweep-queue-delay", "--help"])
        .output()
        .unwrap();
    assert!(sweep_help.status.success());
    let sweep_txt = String::from_utf8_lossy(&sweep_help.stdout);
    for flag in [
        "--queue-delay-min-ms",
        "--queue-delay-max-ms",
        "--tolerance-ms",
    ] {
        assert!(
            sweep_txt.contains(flag),
            "`rewind sweep-queue-delay --help` missing `{flag}`:\n{sweep_txt}"
        );
    }

    let alias_help = Command::new(rewind_bin())
        .args(["queue-delay-sweep", "--help"])
        .output()
        .unwrap();
    assert!(alias_help.status.success());

    let fault_spec_help = Command::new(rewind_bin())
        .args(["fault-spec", "--help"])
        .output()
        .unwrap();
    assert!(fault_spec_help.status.success());
    let fs_txt = String::from_utf8_lossy(&fault_spec_help.stdout);
    for flag in ["--from-trace", "--from-capsule", "--out"] {
        assert!(
            fs_txt.contains(flag),
            "`rewind fault-spec --help` missing `{flag}`:\n{fs_txt}"
        );
    }
}

#[cfg(not(target_os = "linux"))]
#[test]
fn check_netns_rejects_gracefully_on_non_linux() {
    let out = Command::new(rewind_bin())
        .args(["check", "--netns", "--", "tests/test_dummy.py::test_x"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--netns is only supported on Linux")
            && stderr.contains("--port-isolation"),
        "unexpected stderr for `--netns`: {stderr}"
    );
}

#[test]
fn snapshot_doctor_json_outputs_capabilities_and_next_pointers() {
    let toolchains_dir = tempdir().unwrap();
    let out = Command::new(rewind_bin())
        .args(["snapshot-doctor", "--json"])
        .env("REWIND_TOOLCHAINS_DIR", toolchains_dir.path())
        .output()
        .expect("run rewind snapshot-doctor --json");
    assert!(
        out.status.success(),
        "snapshot-doctor failed: exit={:?}, stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );

    let parsed: Value = serde_json::from_slice(&out.stdout).expect("valid snapshot-doctor JSON");
    assert_eq!(parsed["proprietaryRuntimesRequired"], Value::Bool(false));
    assert!(
        parsed["recommendedSnapshotMode"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "missing recommendedSnapshotMode: {parsed}"
    );
    for tool_key in [
        "criu",
        "limactl",
        "appleContainer",
        "vfkit",
        "firecracker",
        "colima",
    ] {
        assert!(
            parsed[tool_key].is_object() && parsed[tool_key]["available"].is_boolean(),
            "missing tool status `{tool_key}` in: {parsed}"
        );
    }
    let next = parsed["next"].as_array().expect("next array");
    let next_commands = parsed["nextCommands"]
        .as_array()
        .expect("nextCommands array");
    assert_eq!(next, next_commands, "next must match nextCommands: {parsed}");
    if cfg!(target_os = "macos") {
        assert!(
            !next.is_empty(),
            "expected non-empty next pointers on macOS when VM prerequisites are missing: {parsed}"
        );
    } else if !(cfg!(target_os = "linux")
        && parsed["recommendedSnapshotMode"] == "turbo"
        && next_commands.is_empty())
    {
        assert!(!next.is_empty(), "expected non-empty next pointers: {parsed}");
    }
}

#[test]
fn jdk_fetch_list_json_outputs_all_vendors_and_versions() {
    let toolchains_dir = tempdir().unwrap();
    let out = Command::new(rewind_bin())
        .args(["jdk-fetch", "--list", "--json"])
        .env("REWIND_TOOLCHAINS_DIR", toolchains_dir.path())
        .output()
        .expect("run rewind jdk-fetch --list --json");
    assert!(
        out.status.success(),
        "jdk-fetch --list --json failed: exit={:?}, stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );

    let parsed: Value = serde_json::from_slice(&out.stdout).expect("valid jdk-fetch JSON");
    assert_eq!(parsed["mode"], "list");
    let matrix = parsed["matrix"].as_array().expect("matrix array");
    assert!(!matrix.is_empty());

    let vendors: std::collections::BTreeSet<&str> = matrix
        .iter()
        .filter_map(|e| e["vendor"].as_str())
        .collect();
    for expected_vendor in [
        "temurin",
        "zulu",
        "zulu-crac",
        "microsoft",
        "corretto",
        "openjdk",
    ] {
        assert!(
            vendors.contains(expected_vendor),
            "missing vendor `{expected_vendor}` in matrix: {vendors:?}"
        );
    }

    let versions: std::collections::BTreeSet<u64> = matrix
        .iter()
        .filter_map(|e| e["version"].as_u64())
        .collect();
    for expected_version in [8, 11, 17, 19, 21, 25] {
        assert!(
            versions.contains(&expected_version),
            "missing version `{expected_version}` in matrix: {versions:?}"
        );
    }

    let next = parsed["next"].as_array().expect("next array");
    assert!(!next.is_empty(), "expected non-empty next pointers: {parsed}");
}

#[test]
fn audit_build_syscalls_offline_trace_flags_undeclared_io_and_passes_when_declared() {
    let proj = tempdir().unwrap();
    let report_dir = proj.path().join("build/reports/rewind");
    fs::create_dir_all(&report_dir).unwrap();
    let fp_path = report_dir.join("cache-fingerprints.json");

    fs::write(
        &fp_path,
        serde_json::to_string_pretty(&json!({
            "tasks": [{
                "taskPath": ":compileJava",
                "hasActions": true,
                "outcome": "EXECUTED",
                "inputFiles": {
                    "src/main/java/App.java": {"size": 12, "mtimeMillis": 100, "sha256": "aaa"}
                },
                "outputFiles": {
                    "build/classes/App.class": {"size": 24, "mtimeMillis": 200, "sha256": "bbb"}
                }
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    let log_path = proj.path().join("build.strace");
    fs::write(
        &log_path,
        format!(
            "101 openat(AT_FDCWD, \"{proj}/src/main/java/App.java\", O_RDONLY) = 3\n\
             101 openat(AT_FDCWD, \"{proj}/secret.env\", O_RDONLY) = 4\n\
             101 openat(AT_FDCWD, \"{proj}/build/classes/App.class\", O_WRONLY|O_CREAT|O_TRUNC, 0644) = 5\n\
             101 openat(AT_FDCWD, \"{proj}/build/untracked.txt\", O_WRONLY|O_CREAT|O_TRUNC, 0644) = 6\n\
             101 rename(\"{proj}/build/tmp/stage.bin\", \"{proj}/build/dist/renamed.bin\") = 0\n\
             101 unlink(\"{proj}/build/stale/deleted.txt\") = 0\n",
            proj = proj.path().display()
        ),
    )
    .unwrap();

    // 1. Undeclared openat/rename/unlink -> exit code 1 with findings and next pointers.
    let fail_out = Command::new(rewind_bin())
        .args([
            "audit-build-syscalls",
            "--dir",
            proj.path().to_str().unwrap(),
            "--syscall-log",
            log_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .expect("run audit-build-syscalls (undeclared)");
    assert_eq!(
        fail_out.status.code(),
        Some(1),
        "expected exit 1, got {:?}, stderr={}",
        fail_out.status.code(),
        String::from_utf8_lossy(&fail_out.stderr)
    );
    let fail_json: Value = serde_json::from_slice(&fail_out.stdout).expect("valid fail JSON");
    assert_eq!(fail_json["passed"], Value::Bool(false));
    let reads: Vec<&str> = fail_json["undeclaredReads"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["path"].as_str())
        .collect();
    let writes: Vec<&str> = fail_json["undeclaredWrites"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["path"].as_str())
        .collect();
    assert!(reads.contains(&"secret.env"), "reads={reads:?}");
    assert!(writes.contains(&"build/untracked.txt"), "writes={writes:?}");
    assert!(writes.contains(&"build/dist/renamed.bin"), "writes={writes:?}");
    assert!(writes.contains(&"build/stale/deleted.txt"), "writes={writes:?}");
    assert!(!fail_json["next"].as_array().unwrap().is_empty());

    // 2. Declare all observed inputs and outputs -> exit code 0.
    fs::write(
        &fp_path,
        serde_json::to_string_pretty(&json!({
            "tasks": [{
                "taskPath": ":compileJava",
                "hasActions": true,
                "outcome": "EXECUTED",
                "inputFiles": {
                    "src/main/java/App.java": {"size": 12, "mtimeMillis": 100, "sha256": "aaa"},
                    "secret.env": {"size": 8, "mtimeMillis": 100, "sha256": "ccc"}
                },
                "outputFiles": {
                    "build/classes/App.class": {"size": 24, "mtimeMillis": 200, "sha256": "bbb"},
                    "build/untracked.txt": {"size": 10, "mtimeMillis": 200, "sha256": "ddd"},
                    "build/dist/renamed.bin": {"size": 10, "mtimeMillis": 200, "sha256": "eee"},
                    "build/stale/deleted.txt": {"size": 0, "mtimeMillis": 200, "sha256": "fff"}
                }
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    let pass_out = Command::new(rewind_bin())
        .args([
            "audit-build-syscalls",
            "--dir",
            proj.path().to_str().unwrap(),
            "--syscall-log",
            log_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .expect("run audit-build-syscalls (declared)");
    assert_eq!(
        pass_out.status.code(),
        Some(0),
        "expected exit 0, got {:?}, stdout={}, stderr={}",
        pass_out.status.code(),
        String::from_utf8_lossy(&pass_out.stdout),
        String::from_utf8_lossy(&pass_out.stderr)
    );
    let pass_json: Value = serde_json::from_slice(&pass_out.stdout).expect("valid pass JSON");
    assert_eq!(pass_json["passed"], Value::Bool(true));
    assert!(pass_json["undeclaredReads"].as_array().unwrap().is_empty());
    assert!(pass_json["undeclaredWrites"].as_array().unwrap().is_empty());
    assert!(!pass_json["next"].as_array().unwrap().is_empty());
}

#[test]
fn new_snapshot_and_vm_flags_appear_in_subcommand_help() {
    let checks: &[(&str, &[&str])] = &[
        (
            "prove",
            &["--snapshot-mode", "--criu-vm", "--snapshot-threshold-steps"],
        ),
        (
            "fork",
            &[
                "--snapshot-mode",
                "--criu-vm",
                "--snapshot-threshold-steps",
                "--jdk-vendor",
                "--jdk-version",
            ],
        ),
        (
            "fork-sweep",
            &[
                "--snapshot-mode",
                "--criu-vm",
                "--snapshot-threshold-steps",
                "--jdk-vendor",
                "--jdk-version",
            ],
        ),
        (
            "minimize",
            &[
                "--snapshot-mode",
                "--criu-vm",
                "--snapshot-threshold-steps",
                "--jdk-vendor",
                "--jdk-version",
            ],
        ),
        (
            "bisect-tasks",
            &["--snapshot-mode", "--criu-vm", "--snapshot-threshold-steps"],
        ),
        (
            "prove-build",
            &["--snapshot-mode", "--criu-vm", "--snapshot-threshold-steps"],
        ),
        (
            "check-build",
            &[
                "--snapshot-mode",
                "--criu-vm",
                "--snapshot-threshold-steps",
                "--vm-offline",
                "--jdk-vendor",
                "--jdk-version",
            ],
        ),
        ("verify-inputs", &["--vm", "--vm-offline", "--criu-vm"]),
        ("audit-relocatability", &["--vm-matrix", "--criu-vm"]),
        (
            "audit-build-syscalls",
            &[
                "--dir",
                "--fingerprints",
                "--syscall-log",
                "--vm",
                "--criu-vm",
                "--gradle-arg",
                "--json",
            ],
        ),
        (
            "jdk-fetch",
            &[
                "--version",
                "--vendor",
                "--os",
                "--arch",
                "--list",
                "--json",
            ],
        ),
        ("snapshot-doctor", &["--criu-vm", "--json"]),
    ];

    for (subcmd, expected_flags) in checks {
        let out = Command::new(rewind_bin())
            .args([subcmd, "--help"])
            .output()
            .unwrap_or_else(|e| panic!("failed running `rewind {subcmd} --help`: {e}"));
        assert!(
            out.status.success(),
            "`rewind {subcmd} --help` exited with {:?}",
            out.status.code()
        );
        let help = String::from_utf8_lossy(&out.stdout);
        for flag in *expected_flags {
            assert!(
                help.contains(flag),
                "`rewind {subcmd} --help` missing `{flag}`:\n{help}"
            );
        }
    }
}
