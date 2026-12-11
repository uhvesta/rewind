//! Fault specification extraction (`rewind fault-spec`) CLI handler.

use crate::pointers::{attach_next_json, print_next_pointers, shell_quote_arg};
use anyhow::{bail, Context, Result};
use clap::Args;
use rewind_cli_common::commands::{flush_ignoring_broken_pipe, write_line_ignoring_broken_pipe};
use rewind_core::capsule::CapsuleV1;
use rewind_core::fault_spec::{build_fault_spec_from_inputs, FaultSpecV1};
use serde_json::Value;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

/// CLI arguments for `rewind fault-spec`.
#[derive(Clone, Debug, Args)]
pub struct FaultSpecArgs {
    /// Extract fault rules from a raw stack trace or log file (`-` reads stdin).
    #[arg(long = "from-trace", value_name = "PATH")]
    pub from_trace: Option<PathBuf>,

    /// Extract fault rules and test target from a `capsule-v1.json` snapshot.
    #[arg(long = "from-capsule", value_name = "PATH")]
    pub from_capsule: Option<PathBuf>,

    /// Write the generated `rewind-fault-spec/v1` JSON document to this file.
    #[arg(long, value_name = "PATH")]
    pub out: Option<PathBuf>,

    /// Emit machine-readable JSON (`rewind-fault-spec/v1`) including `"next"` pointers.
    #[arg(long)]
    pub json: bool,
}

fn read_trace_input(path: &Path, stdin_override: Option<&str>) -> Result<String> {
    if path == Path::new("-") {
        if let Some(s) = stdin_override {
            return Ok(s.to_string());
        }
        let mut buf = String::new();
        io::stdin()
            .read_to_string(&mut buf)
            .context("failed to read trace from stdin")?;
        return Ok(buf);
    }
    fs::read_to_string(path)
        .with_context(|| format!("failed to read trace file {}", path.display()))
}

fn infer_target_suffix(capsule: Option<&CapsuleV1>) -> String {
    let Some(cap) = capsule else {
        return String::new();
    };
    for run in &cap.test_runs {
        if run.outcome.eq_ignore_ascii_case("passed")
            || run.outcome.eq_ignore_ascii_case("skipped")
        {
            continue;
        }
        let method = run.method_name.trim();
        if let Some(cls) = run
            .class_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let target = if method.is_empty() {
                cls.to_string()
            } else {
                format!("{cls}#{method}")
            };
            return format!(" --runtime jvm --junit -- {}", shell_quote_arg(&target));
        }
        if !method.is_empty() {
            return format!(" -- {}", shell_quote_arg(method));
        }
    }
    String::new()
}

/// Build actionable `next:` CLI commands for an extracted `FaultSpecV1`.
pub fn build_fault_spec_next_pointers(
    spec: &FaultSpecV1,
    out_path: Option<&Path>,
    capsule: Option<&CapsuleV1>,
) -> Vec<String> {
    let target_suffix = infer_target_suffix(capsule);
    let cmd = if let Some(out) = out_path {
        format!(
            "rewind check --fault-spec {}{target_suffix}",
            shell_quote_arg(&out.to_string_lossy())
        )
    } else if !spec.rules.is_empty() {
        let flags: Vec<String> = spec
            .rules
            .iter()
            .map(|r| format!("--fault-spec {}", shell_quote_arg(&r.to_inline_string())))
            .collect();
        format!("rewind check {}{target_suffix}", flags.join(" "))
    } else {
        format!("rewind check{target_suffix}")
    };
    vec![cmd]
}

fn emit_fault_spec_output(
    spec: &FaultSpecV1,
    out_path: Option<&Path>,
    next: &[String],
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json_mode {
        let mut val = serde_json::to_value(spec)?;
        if let Value::Object(ref mut map) = val {
            if let Some(path) = out_path {
                map.insert(
                    "outPath".to_string(),
                    Value::String(path.to_string_lossy().into_owned()),
                );
            }
        }
        let val = attach_next_json(val, next.to_vec());
        write_line_ignoring_broken_pipe(
            out,
            format_args!("{}", serde_json::to_string_pretty(&val)?),
        )?;
        return flush_ignoring_broken_pipe(out);
    }

    let mut keep = write_line_ignoring_broken_pipe(
        out,
        format_args!(
            "fault-spec: extracted {} rule(s) (schemaVersion={})",
            spec.rules.len(),
            spec.schema_version
        ),
    )?;

    for (idx, rule) in spec.rules.iter().enumerate() {
        if !keep {
            break;
        }
        let inline = rule.to_inline_string();
        let preview = serde_json::to_string(rule)?;
        keep = write_line_ignoring_broken_pipe(
            out,
            format_args!("  [{idx}] {inline}  ({preview})"),
        )?;
    }

    if keep {
        if let Some(path) = out_path {
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!("wrote {}", path.display()),
            )?;
        } else {
            let pretty = serde_json::to_string_pretty(spec)?;
            for line in pretty.lines() {
                if !write_line_ignoring_broken_pipe(out, format_args!("{line}"))? {
                    keep = false;
                    break;
                }
            }
        }
    }

    if keep {
        print_next_pointers(out, next)?;
    }
    flush_ignoring_broken_pipe(out)
}

fn execute_fault_spec_with_io(
    args: &FaultSpecArgs,
    stdin_override: Option<&str>,
    out: &mut impl Write,
) -> Result<i32> {
    if args.from_trace.is_none() && args.from_capsule.is_none() {
        bail!("fault-spec requires at least one of --from-trace or --from-capsule");
    }

    let trace = match args.from_trace.as_deref() {
        Some(path) => Some(read_trace_input(path, stdin_override)?),
        None => None,
    };
    let capsule = match args.from_capsule.as_deref() {
        Some(path) => Some(CapsuleV1::read_from_file(path)?),
        None => None,
    };

    let spec = build_fault_spec_from_inputs(trace.as_deref(), capsule.as_ref());
    if let Some(out_path) = args.out.as_deref() {
        spec.write_to_file(out_path)?;
    }

    let next = build_fault_spec_next_pointers(&spec, args.out.as_deref(), capsule.as_ref());
    emit_fault_spec_output(&spec, args.out.as_deref(), &next, args.json, out)?;
    Ok(0)
}

/// CLI handler for `rewind fault-spec`.
pub fn handle_fault_spec(args: &FaultSpecArgs) -> Result<i32> {
    let stdout = io::stdout();
    let mut out = stdout.lock();
    execute_fault_spec_with_io(args, None, &mut out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use rewind_core::capsule::{CapsuleHostInfo, CapsuleTestRun, CAPSULE_SCHEMA_VERSION};
    use rewind_core::fault_spec::{FaultAction, FaultBoundary, FaultRule, FAULT_SPEC_SCHEMA_VERSION};
    use tempfile::tempdir;

    #[test]
    fn fault_spec_args_require_at_least_one_input() {
        let args = FaultSpecArgs {
            from_trace: None,
            from_capsule: None,
            out: None,
            json: false,
        };
        let mut buf = Vec::new();
        let err = execute_fault_spec_with_io(&args, None, &mut buf)
            .unwrap_err()
            .to_string();
        assert!(err.contains("--from-trace") && err.contains("--from-capsule"));
    }

    #[test]
    fn fault_spec_args_parse_flags() {
        #[derive(Parser)]
        struct Wrap {
            #[command(flatten)]
            args: FaultSpecArgs,
        }

        let parsed = Wrap::try_parse_from([
            "fault-spec",
            "--from-trace",
            "-",
            "--from-capsule",
            "cap.json",
            "--out",
            "spec.json",
            "--json",
        ])
        .unwrap();
        assert_eq!(parsed.args.from_trace, Some(PathBuf::from("-")));
        assert_eq!(parsed.args.from_capsule, Some(PathBuf::from("cap.json")));
        assert_eq!(parsed.args.out, Some(PathBuf::from("spec.json")));
        assert!(parsed.args.json);
    }

    #[test]
    fn fault_spec_extracts_from_stdin_trace_and_capsule_with_out_and_json() {
        let dir = tempdir().unwrap();
        let capsule_path = dir.path().join("capsule-v1.json");
        let out_path = dir.path().join("fault-spec.json");

        let capsule = CapsuleV1 {
            schema_version: CAPSULE_SCHEMA_VERSION.to_string(),
            created_at: "2026-12-11T00:00:00Z".to_string(),
            profile_tier: None,
            requested_tasks: vec!["test".to_string()],
            build_outcome: Some("FAILED".to_string()),
            host: CapsuleHostInfo::default(),
            git: None,
            tasks: Vec::new(),
            test_launches: Vec::new(),
            test_runs: vec![
                CapsuleTestRun {
                    order: 0,
                    task_path: ":test".to_string(),
                    class_name: Some("com.example.PassingTest".to_string()),
                    method_name: "ok".to_string(),
                    display_name: "ok()".to_string(),
                    outcome: "PASSED".to_string(),
                    start_ms: 0,
                    duration_ms: 1,
                    fork: None,
                    failure_message: None,
                    failure_stack: Vec::new(),
                    exception_chain: Vec::new(),
                },
                CapsuleTestRun {
                    order: 1,
                    task_path: ":test".to_string(),
                    class_name: Some("com.example.ClientTest".to_string()),
                    method_name: "testRetry".to_string(),
                    display_name: "testRetry()".to_string(),
                    outcome: "FAILED".to_string(),
                    start_ms: 1,
                    duration_ms: 20,
                    fork: None,
                    failure_message: Some("HTTP/2 503 Service Unavailable".to_string()),
                    failure_stack: Vec::new(),
                    exception_chain: Vec::new(),
                },
            ],
            failures: Vec::new(),
            tier1_events_path: None,
            tier2_sketch_path: None,
            truncation: None,
        };
        fs::write(&capsule_path, serde_json::to_string_pretty(&capsule).unwrap()).unwrap();

        let args = FaultSpecArgs {
            from_trace: Some(PathBuf::from("-")),
            from_capsule: Some(capsule_path),
            out: Some(out_path.clone()),
            json: true,
        };
        let trace = "java.net.http.HttpTimeoutException: request timed out after 500ms calling https://api.example.com/v1/orders\n";
        let mut buf = Vec::new();
        let code = execute_fault_spec_with_io(&args, Some(trace), &mut buf).unwrap();
        assert_eq!(code, 0);

        let val: Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(val["schemaVersion"], FAULT_SPEC_SCHEMA_VERSION);
        assert_eq!(val["outPath"], out_path.to_string_lossy().as_ref());
        assert_eq!(val["rules"].as_array().unwrap().len(), 2);
        let next = val["next"].as_array().unwrap();
        assert_eq!(next.len(), 1);
        let cmd = next[0].as_str().unwrap();
        assert!(cmd.starts_with("rewind check --fault-spec "));
        assert!(cmd.contains("fault-spec.json"));
        assert!(cmd.ends_with(" --runtime jvm --junit -- com.example.ClientTest#testRetry"));

        let written = FaultSpecV1::read_from_file(&out_path).unwrap();
        assert_eq!(written.rules.len(), 2);
    }

    #[test]
    fn fault_spec_text_mode_without_out_emits_inline_flags_and_empty_fallback() {
        let dir = tempdir().unwrap();
        let trace_path = dir.path().join("trace.log");
        fs::write(
            &trace_path,
            "io.grpc.StatusRuntimeException: UNAVAILABLE: /pkg.Svc/Call\n",
        )
        .unwrap();

        let args = FaultSpecArgs {
            from_trace: Some(trace_path),
            from_capsule: None,
            out: None,
            json: false,
        };
        let mut buf = Vec::new();
        execute_fault_spec_with_io(&args, None, &mut buf).unwrap();
        let txt = String::from_utf8(buf).unwrap();
        assert!(txt.contains("fault-spec: extracted 1 rule(s) (schemaVersion=rewind-fault-spec/v1)"));
        assert!(txt.contains("\"schemaVersion\": \"rewind-fault-spec/v1\""));
        assert!(txt.contains("next: rewind check --fault-spec "));
        assert!(txt.contains("status_code:UNAVAILABLE"));

        // Empty rules fallback
        let empty_spec = FaultSpecV1::default();
        let cap = CapsuleV1 {
            schema_version: CAPSULE_SCHEMA_VERSION.to_string(),
            created_at: "2026-12-11T00:00:00Z".to_string(),
            profile_tier: None,
            requested_tasks: Vec::new(),
            build_outcome: None,
            host: CapsuleHostInfo::default(),
            git: None,
            tasks: Vec::new(),
            test_launches: Vec::new(),
            test_runs: vec![CapsuleTestRun {
                order: 0,
                task_path: ":test".to_string(),
                class_name: None,
                method_name: "test_only".to_string(),
                display_name: "test_only".to_string(),
                outcome: "FAILED".to_string(),
                start_ms: 0,
                duration_ms: 1,
                fork: None,
                failure_message: None,
                failure_stack: Vec::new(),
                exception_chain: Vec::new(),
            }],
            failures: Vec::new(),
            tier1_events_path: None,
            tier2_sketch_path: None,
            truncation: None,
        };
        let empty_next = build_fault_spec_next_pointers(&empty_spec, None, Some(&cap));
        assert_eq!(empty_next, vec!["rewind check -- test_only"]);

        // Inline rule quoting check
        let single_spec = FaultSpecV1 {
            schema_version: FAULT_SPEC_SCHEMA_VERSION.to_string(),
            description: None,
            rules: vec![FaultRule {
                boundary: FaultBoundary::Http,
                authority: Some("api.example.com".to_string()),
                path_or_method: Some("/v1/orders".to_string()),
                nth_call: Some(1),
                seed: None,
                action: FaultAction::StreamReset,
            }],
        };
        let inline_next = build_fault_spec_next_pointers(&single_spec, None, None);
        assert_eq!(
            inline_next,
            vec!["rewind check --fault-spec 'http:api.example.com:/v1/orders:1=stream_reset'"]
        );
    }
}
