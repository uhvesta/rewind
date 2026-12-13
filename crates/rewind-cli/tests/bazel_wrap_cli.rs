//! End-to-end checks of `rewind bazel-wrap` as a process (F-TRUST-06): `--json` keeps stdout
//! a single JSON document, signal death keeps its exit code, `--capsule-out` works outside Bazel.
#![cfg(unix)]

use serde_json::Value;
use std::path::PathBuf;
use std::process::{Command, Output};
use tempfile::tempdir;

fn rewind_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rewind"))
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
fn bazel_wrap_python_reports_not_supported_with_warning() {
    let out = bazel_wrap(&["--runtime", "python", "--json", "--", "/bin/echo", "CHILD"]);
    assert_eq!(out.status.code(), Some(0));
    let report = single_json(&out.stdout);
    assert_eq!(report["instrumentation"]["schedulerActivation"], "not_supported");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("CHILD"), "{stderr}");
    assert!(stderr.contains("WITHOUT the Rewind scheduler"), "{stderr}");
}
