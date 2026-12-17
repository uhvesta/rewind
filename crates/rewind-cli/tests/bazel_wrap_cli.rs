//! End-to-end checks of `rewind bazel-wrap` as a process (F-TRUST-06): `--json` keeps stdout
//! a single JSON document, signal death keeps its exit code, `--capsule-out` works outside Bazel.
#![cfg(unix)]

use serde_json::Value;
use std::path::PathBuf;
use std::process::{Command, Output};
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
    std::fs::canonicalize(&p).unwrap_or(p)
}

/// Run `rewind bazel-wrap <args>` outside any Bazel test environment.
fn bazel_wrap(args: &[&str]) -> Output {
    let mut cmd = Command::new(rewind_bin());
    cmd.arg("bazel-wrap").args(args);
    for (key, _) in std::env::vars() {
        if key.starts_with("TEST_") {
            cmd.env_remove(key);
        }
    }
    cmd.output().expect("run rewind bazel-wrap")
}

fn single_json(stdout: &[u8]) -> Value {
    // `from_slice` rejects trailing non-whitespace: stdout must be exactly one JSON value.
    serde_json::from_slice(stdout).unwrap_or_else(|e| {
        panic!(
            "stdout is not a single JSON document ({e}):\n{}",
            String::from_utf8_lossy(stdout)
        )
    })
}

#[test]
fn bazel_wrap_json_stdout_is_one_document_and_child_output_goes_to_stderr() {
    let out = bazel_wrap(&[
        "--json",
        "--",
        "/bin/sh",
        "-c",
        "echo CHILD_OUT; echo CHILD_ERR >&2; exit 3",
    ]);
    assert_eq!(out.status.code(), Some(3));
    let report = single_json(&out.stdout);
    assert_eq!(report["exitCode"], 3);
    assert_eq!(report["instrumentation"]["schedulerActivation"], "passthrough");
    assert!(report["reproduceNote"].as_str().unwrap().contains("TEST_TARGET not set"));
    assert!(!report["reproduceCommand"].as_str().unwrap().contains("//..."));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("CHILD_OUT") && stderr.contains("CHILD_ERR"), "{stderr}");
}

#[test]
fn bazel_wrap_human_mode_passes_child_stdout_through() {
    let out = bazel_wrap(&["--", "/bin/sh", "-c", "echo CHILD_OUT"]);
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.starts_with("CHILD_OUT\n"), "{stdout}");
    assert!(stdout.contains("bazel-wrap: runtime=Unknown exit_code=0"), "{stdout}");
}

#[test]
fn bazel_wrap_signal_death_exits_128_plus_signal() {
    let out = bazel_wrap(&["--json", "--", "/bin/sh", "-c", "kill -TERM $$"]);
    assert_eq!(out.status.code(), Some(143));
    let report = single_json(&out.stdout);
    assert_eq!(report["exitCode"], 143);
    assert_eq!(report["terminationSignal"], 15);
}

#[test]
fn bazel_wrap_capsule_out_writes_capsule_outside_bazel() {
    let tmp = tempdir().unwrap();
    let capsule = tmp.path().join("nested").join("capsule.json");
    let out = bazel_wrap(&[
        "--json",
        "--capsule-out",
        capsule.to_str().unwrap(),
        "--",
        "/bin/sh",
        "-c",
        "exit 1",
    ]);
    assert_eq!(out.status.code(), Some(1));
    let report = single_json(&out.stdout);
    assert_eq!(report["capsulePath"], capsule.to_str().unwrap());
    let raw: Value = serde_json::from_slice(&std::fs::read(&capsule).unwrap()).unwrap();
    assert_eq!(raw["schemaVersion"], "rewind-bazel-capsule/v1");
    assert_eq!(raw["exitCode"], 1);
}

#[test]
fn bazel_wrap_python_fails_closed_without_session_receipt() {
    let out = bazel_wrap(&["--runtime", "python", "--json", "--", "/bin/echo", "CHILD"]);
    // Fail closed: wrapped command exited 0 without writing REWIND_SESSION_REPORT,
    // so bazel-wrap refuses to report a false pass.
    assert_eq!(out.status.code(), Some(1));
    let report = single_json(&out.stdout);
    assert_eq!(report["exitCode"], 1);
    assert_eq!(report["wrappedExitCode"], 0);
    assert_eq!(report["passed"], false);
    let refusal = report["refusal"]
        .as_str()
        .expect("expected refusal message when session receipt is missing");
    assert!(refusal.contains("refusing to report success"), "{refusal}");
    assert_eq!(
        report["instrumentation"]["schedulerActivation"],
        "requested_unconfirmed"
    );
    let reason = report["instrumentation"]["reason"]
        .as_str()
        .expect("expected instrumentation reason");
    assert!(reason.contains("REWINDPY_AUTO_PATCH=1"), "{reason}");
    assert!(reason.contains("session receipt"), "{reason}");
    assert!(
        report["invocation"]["env"]["REWIND_SESSION_REPORT"].is_string(),
        "expected REWIND_SESSION_REPORT in invocation env: {}",
        report["invocation"]["env"]
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("CHILD"), "{stderr}");
    assert!(stderr.contains("refusing to report success"), "{stderr}");
    assert!(
        stderr.contains("Python scheduler activation requested_unconfirmed"),
        "{stderr}"
    );
}

#[test]
fn ah_rust_13_sigterm_and_sigint_to_bazel_wrap_kill_child_group_and_exit_with_signal_code() {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    for (sig_flag, expected_code) in [("-TERM", 143), ("-INT", 130)] {
        let tmp = tempdir().unwrap();
        let pid_file = tmp.path().join("pids.txt");
        let shell_script = format!(
            "sleep 300 &\necho $! >> \"{}\"\necho $$ >> \"{}\"\nwait",
            pid_file.display(),
            pid_file.display()
        );
        let mut cmd = Command::new(rewind_bin());
        cmd.args([
            "bazel-wrap",
            "--json",
            "--",
            "/bin/sh",
            "-c",
            &shell_script,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        for (key, _) in std::env::vars() {
            if key.starts_with("TEST_") {
                cmd.env_remove(key);
            }
        }
        let mut child = cmd.spawn().expect("spawn rewind bazel-wrap");
        let wrap_pid = child.id().to_string();

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut pids: Vec<String> = Vec::new();
        while Instant::now() < deadline {
            if let Ok(raw) = std::fs::read_to_string(&pid_file) {
                let lines: Vec<String> = raw
                    .lines()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .collect();
                if lines.len() >= 2 {
                    pids = lines;
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(
            pids.len() >= 2,
            "wrapped process did not record leader + sleeper pids ({sig_flag})"
        );

        let sig_res = Command::new("kill")
            .args([sig_flag, &wrap_pid])
            .status()
            .expect("send signal to rewind bazel-wrap");
        assert!(sig_res.success(), "kill {sig_flag} {wrap_pid} failed");

        let wait_deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(st) = child.try_wait().unwrap() {
                break st;
            }
            if Instant::now() >= wait_deadline {
                let _ = child.kill();
                panic!("rewind bazel-wrap did not exit promptly after {sig_flag}");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(
            status.code(),
            Some(expected_code),
            "expected signal-derived exit code {expected_code} for {sig_flag}"
        );

        for p in &pids {
            let alive = Command::new("kill").args(["-0", p]).status().unwrap();
            assert!(
                !alive.success(),
                "child/descendant pid {p} leaked after {sig_flag} to rewind bazel-wrap"
            );
        }
    }
}
