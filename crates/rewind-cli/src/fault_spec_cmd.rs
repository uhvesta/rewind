//! Fault specification extraction (`rewind fault-spec`) CLI handler.

use crate::pointers::{attach_next_json, print_next_pointers, shell_quote_arg};
use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand};
use rewind_cli_common::commands::{flush_ignoring_broken_pipe, write_line_ignoring_broken_pipe};
use rewind_core::capsule::CapsuleV1;
use rewind_core::fault_spec::{
    build_fault_spec_from_inputs, evaluate_fault_proof, FaultAction, FaultBoundary,
    FaultProofVerdict, FaultRule, FaultSpecV1, FaultTelemetry, FAULT_SPEC_SCHEMA_VERSION,
};
use rewind_core::prerequisites::{detect_missing_prerequisites, MissingPrerequisite};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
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

    /// Subcommand (`verify`, `create`, `from-recording`).
    #[command(subcommand)]
    pub subcommand: Option<FaultSpecSubcommand>,
}

/// Subcommands under `rewind fault-spec`.
#[derive(Clone, Debug, Subcommand)]
pub enum FaultSpecSubcommand {
    /// Verify whether a run reached, matched, and injected a configured fault spec.
    Verify(FaultSpecVerifyArgs),
    /// Create a `rewind-fault-spec/v1` fault or replay-response rule from CLI flags.
    Create(FaultSpecCreateArgs),
    /// Generate `replay_response` rules from recorded HTTP/gRPC call entries.
    FromRecording(FaultSpecFromRecordingArgs),
}

/// CLI arguments for `rewind fault-spec verify`.
#[derive(Clone, Debug, Args)]
pub struct FaultSpecVerifyArgs {
    /// Path to the Rewind run directory containing `fault-telemetry.json` and logs.
    #[arg(value_name = "RUN_DIR")]
    pub run_dir: PathBuf,

    /// Optional `rewind-fault-spec/v1` JSON file to verify against.
    #[arg(long, value_name = "PATH")]
    pub spec: Option<PathBuf>,

    /// Explicitly mark the run outcome as failed (otherwise inferred from `manifest.json`).
    #[arg(long = "outcome-failed")]
    pub outcome_failed: bool,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,
}

/// CLI arguments for `rewind fault-spec create`.
#[derive(Clone, Debug, Args)]
pub struct FaultSpecCreateArgs {
    /// Target network/RPC boundary (`http`, `grpc`, `socket`, or `any`).
    #[arg(long, default_value = "http", value_name = "BOUNDARY")]
    pub boundary: String,

    /// Target host or `host:port` authority pattern.
    #[arg(long, value_name = "HOST[:PORT]")]
    pub authority: Option<String>,

    /// Target HTTP path or gRPC method pattern.
    #[arg(long, value_name = "PATH_OR_METHOD")]
    pub path: Option<String>,

    /// 1-based call index to match.
    #[arg(long = "nth-call", value_name = "N")]
    pub nth_call: Option<u32>,

    /// Optional schedule seed filter.
    #[arg(long, value_name = "SEED")]
    pub seed: Option<u64>,

    /// Optional fault action shorthand (defaults to `replay_response`).
    #[arg(long, value_name = "ACTION")]
    pub action: Option<String>,

    /// HTTP status code for `replay_response` (e.g. `200`).
    #[arg(long = "http-status", value_name = "CODE")]
    pub http_status: Option<u16>,

    /// Response header (`KEY:VALUE` or `KEY=VALUE`), repeatable.
    #[arg(long = "header", value_name = "KEY:VALUE")]
    pub header: Vec<String>,

    /// Inline HTTP response body string for `replay_response`.
    #[arg(long, value_name = "STRING")]
    pub body: Option<String>,

    /// Read UTF-8 HTTP response body content from file for `replay_response`.
    #[arg(long = "body-file", value_name = "PATH")]
    pub body_file: Option<PathBuf>,

    /// Treat `--body` / `--body-file` as base64-encoded bytes.
    #[arg(long = "body-base64")]
    pub body_base64: bool,

    /// gRPC status name or code for `replay_response` (e.g. `OK`).
    #[arg(long = "grpc-status", value_name = "STATUS")]
    pub grpc_status: Option<String>,

    /// gRPC response payload string for `replay_response`.
    #[arg(long = "grpc-payload", value_name = "STRING")]
    pub grpc_payload: Option<String>,

    /// Treat `--grpc-payload` as base64-encoded bytes.
    #[arg(long = "grpc-payload-base64")]
    pub grpc_payload_base64: bool,

    /// Artificial delay in milliseconds before delivering the replayed response.
    #[arg(long = "delay-ms", value_name = "MS")]
    pub delay_ms: Option<u64>,

    /// Optional description stored in the generated `rewind-fault-spec/v1` document.
    #[arg(long, value_name = "TEXT")]
    pub description: Option<String>,

    /// Write the generated `rewind-fault-spec/v1` JSON document to this file.
    #[arg(long, value_name = "PATH")]
    pub out: Option<PathBuf>,

    /// Emit machine-readable JSON (`rewind-fault-spec/v1`) including `"next"` pointers.
    #[arg(long)]
    pub json: bool,
}

/// CLI arguments for `rewind fault-spec from-recording`.
#[derive(Clone, Debug, Args)]
pub struct FaultSpecFromRecordingArgs {
    /// Path to a recorded calls file (JSON array, `{calls|entries|recordings: [...]}`, or JSONL).
    #[arg(value_name = "PATH")]
    pub path: PathBuf,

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

fn non_empty_trimmed(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

fn verdict_as_str(verdict: FaultProofVerdict) -> &'static str {
    match verdict {
        FaultProofVerdict::NotConfigured => "not_configured",
        FaultProofVerdict::FaultInjected => "fault_injected",
        FaultProofVerdict::FaultMatchedNotInjected => "fault_matched_not_injected",
        FaultProofVerdict::TargetReachedNotMatched => "target_reached_not_matched",
        FaultProofVerdict::TargetNotReached => "target_not_reached",
    }
}

fn value_indicates_failure(val: &Value) -> bool {
    let status_is_fail = val
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|s| {
            rewind_core::schema::RunStatus::from_str_name(s)
                .map_or_else(
                    || s.eq_ignore_ascii_case("fail") || s.eq_ignore_ascii_case("failed"),
                    |st| !st.is_pass(),
                )
        });
    let outcome_is_fail = val
        .get("outcome")
        .and_then(Value::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("fail") || s.eq_ignore_ascii_case("failed"));
    let exit_nonzero = val
        .get("exitCode")
        .or_else(|| val.get("exit_code"))
        .and_then(Value::as_i64)
        .is_some_and(|code| code != 0);
    let has_failure = val.get("failure").is_some_and(|f| !f.is_null());
    status_is_fail || outcome_is_fail || exit_nonzero || has_failure
}

fn infer_outcome_failed_from_run_dir(run_dir: &Path) -> Result<bool> {
    let run_json_path = run_dir.join("run.json");
    if run_json_path.is_file() {
        let raw = fs::read_to_string(&run_json_path)
            .with_context(|| format!("failed to read run record {}", run_json_path.display()))?;
        let val: Value = serde_json::from_str(&raw)
            .with_context(|| format!("invalid JSON in run record {}", run_json_path.display()))?;
        return Ok(value_indicates_failure(&val));
    }
    let manifest_path = run_dir.join("manifest.json");
    if !manifest_path.is_file() {
        return Ok(false);
    }
    let raw = fs::read_to_string(&manifest_path).with_context(|| {
        format!(
            "failed to read run manifest {}",
            manifest_path.display()
        )
    })?;
    let val: Value = serde_json::from_str(&raw).with_context(|| {
        format!(
            "invalid JSON in run manifest {}",
            manifest_path.display()
        )
    })?;
    Ok(value_indicates_failure(&val))
}

fn collect_run_logs(run_dir: &Path) -> Result<String> {
    const LOG_FILES: &[&str] = &["output.log", "stderr.log", "stdout.log", "run.log"];
    let mut combined = String::new();
    for name in LOG_FILES {
        let path = run_dir.join(name);
        if path.is_file() {
            let bytes = fs::read(&path)
                .with_context(|| format!("failed to read log file {}", path.display()))?;
            let text = String::from_utf8_lossy(&bytes);
            if !text.is_empty() {
                if !combined.is_empty() && !combined.ends_with('\n') {
                    combined.push('\n');
                }
                combined.push_str(&text);
            }
        }
    }
    Ok(combined)
}

fn build_verify_next_pointers(
    verdict: FaultProofVerdict,
    missing_prerequisites: &[MissingPrerequisite],
) -> Vec<String> {
    let mut next = Vec::new();
    for prereq in missing_prerequisites {
        if let Some(snippet) = &prereq.replay_spec_snippet {
            if !next.contains(snippet) {
                next.push(snippet.clone());
            }
        }
    }
    if next.is_empty() {
        match verdict {
            FaultProofVerdict::TargetNotReached => {
                next.push(
                    "rewind fault-spec create --boundary http --authority <host> --http-status 200 --body '{}' --out replay.json"
                        .to_string(),
                );
            }
            FaultProofVerdict::TargetReachedNotMatched => {
                next.push(
                    "rewind fault-spec create --boundary http --authority <host> --path <path> --out fault-spec.json"
                        .to_string(),
                );
            }
            FaultProofVerdict::FaultMatchedNotInjected => {
                next.push("rewind check --fault-spec <spec.json> -- <target>".to_string());
            }
            FaultProofVerdict::NotConfigured | FaultProofVerdict::FaultInjected => {}
        }
    }
    next
}

fn execute_fault_spec_verify(
    verify_args: &FaultSpecVerifyArgs,
    top_json: bool,
    out: &mut impl Write,
) -> Result<i32> {
    let json_mode = verify_args.json || top_json;
    let spec = match verify_args.spec.as_deref() {
        Some(path) => FaultSpecV1::read_from_file(path)?,
        None => FaultSpecV1::default(),
    };
    let outcome_failed = if verify_args.outcome_failed {
        true
    } else {
        infer_outcome_failed_from_run_dir(&verify_args.run_dir)?
    };
    let telemetry_opt = FaultTelemetry::read_from_run_dir(&verify_args.run_dir)?;
    let telemetry_found = telemetry_opt.is_some();
    let telemetry = telemetry_opt.unwrap_or_default();

    let proof = evaluate_fault_proof(&spec, &telemetry, outcome_failed);
    let combined_logs = collect_run_logs(&verify_args.run_dir)?;
    let missing_prerequisites =
        detect_missing_prerequisites(&combined_logs, proof.target_call_reached);
    let next = build_verify_next_pointers(proof.verdict, &missing_prerequisites);

    if json_mode {
        let mut val = serde_json::to_value(&proof)?;
        if let Value::Object(ref mut map) = val {
            map.insert(
                "missingPrerequisites".to_string(),
                serde_json::to_value(&missing_prerequisites)?,
            );
            map.insert("telemetryFound".to_string(), Value::Bool(telemetry_found));
        }
        let val = attach_next_json(val, next);
        write_line_ignoring_broken_pipe(
            out,
            format_args!("{}", serde_json::to_string_pretty(&val)?),
        )?;
        flush_ignoring_broken_pipe(out)?;
    } else {
        let mut keep = write_line_ignoring_broken_pipe(
            out,
            format_args!("verdict: {}", verdict_as_str(proof.verdict)),
        )?;
        if keep {
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!("target_call_reached: {}", proof.target_call_reached),
            )?;
        }
        if keep {
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!("fault_matched: {}", proof.fault_matched),
            )?;
        }
        if keep {
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!("fault_injected: {}", proof.fault_injected),
            )?;
        }
        if keep {
            if let Some(warning) = &proof.warning {
                keep = write_line_ignoring_broken_pipe(out, format_args!("warning: {warning}"))?;
            }
        }
        if keep {
            let matched = if proof.matched_rules.is_empty() {
                "none".to_string()
            } else {
                proof.matched_rules.join(", ")
            };
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!("matched_rules: {matched}"),
            )?;
        }
        if keep {
            let observed = if proof.observed_calls.is_empty() {
                "none".to_string()
            } else {
                proof.observed_calls.join(", ")
            };
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!("observed_calls: {observed}"),
            )?;
        }
        if keep && !missing_prerequisites.is_empty() {
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!("missing_prerequisites: {}", missing_prerequisites.len()),
            )?;
            for prereq in &missing_prerequisites {
                if !keep {
                    break;
                }
                keep = write_line_ignoring_broken_pipe(
                    out,
                    format_args!(
                        "  - kind={} service_hint={} occurred_before_target_call={}",
                        prereq.kind, prereq.service_hint, prereq.occurred_before_target_call
                    ),
                )?;
                if keep {
                    keep = write_line_ignoring_broken_pipe(
                        out,
                        format_args!("    suggested_fix: {}", prereq.suggested_fix),
                    )?;
                }
                if keep {
                    if let Some(snippet) = &prereq.replay_spec_snippet {
                        keep = write_line_ignoring_broken_pipe(
                            out,
                            format_args!("    replay_spec_snippet: {snippet}"),
                        )?;
                    }
                }
            }
        }
        if keep {
            print_next_pointers(out, &next)?;
        }
        flush_ignoring_broken_pipe(out)?;
    }

    let exit_code = match proof.verdict {
        FaultProofVerdict::FaultInjected | FaultProofVerdict::NotConfigured => 0,
        FaultProofVerdict::TargetNotReached
        | FaultProofVerdict::TargetReachedNotMatched
        | FaultProofVerdict::FaultMatchedNotInjected => 1,
    };
    Ok(exit_code)
}

fn parse_header_flag(raw: &str) -> Result<(String, String)> {
    let Some(idx) = raw.find([':', '=']) else {
        bail!("invalid --header '{raw}': expected KEY:VALUE or KEY=VALUE");
    };
    let key = raw[..idx].trim();
    if key.is_empty() {
        bail!("invalid --header '{raw}': header name must not be empty");
    }
    let value = raw[idx + 1..].trim();
    Ok((key.to_string(), value.to_string()))
}

fn execute_fault_spec_create(
    create_args: &FaultSpecCreateArgs,
    top_out: Option<&Path>,
    top_json: bool,
    out: &mut impl Write,
) -> Result<i32> {
    let boundary = FaultBoundary::from_str_name(&create_args.boundary).ok_or_else(|| {
        anyhow::anyhow!(
            "unsupported fault boundary '{}' (expected http, grpc, socket, or any)",
            create_args.boundary
        )
    })?;

    if create_args.body.is_some() && create_args.body_file.is_some() {
        bail!("cannot specify both --body and --body-file");
    }
    let resolved_body = match (&create_args.body, &create_args.body_file) {
        (Some(inline), None) => Some(inline.clone()),
        (None, Some(path)) => Some(fs::read_to_string(path).with_context(|| {
            format!("failed to read --body-file {}", path.display())
        })?),
        (None, None) => None,
        (Some(_), Some(_)) => unreachable!(),
    };

    let mut parsed_headers = BTreeMap::new();
    for raw_header in &create_args.header {
        let (k, v) = parse_header_flag(raw_header)?;
        parsed_headers.insert(k, v);
    }

    let has_replay_flags = create_args.http_status.is_some()
        || !parsed_headers.is_empty()
        || resolved_body.is_some()
        || create_args.body_base64
        || create_args.grpc_status.is_some()
        || create_args.grpc_payload.is_some()
        || create_args.grpc_payload_base64
        || create_args.delay_ms.is_some();

    let action = match create_args.action.as_deref() {
        Some(raw_action) => {
            let parsed = FaultAction::parse_str(raw_action)?;
            match parsed {
                FaultAction::ReplayResponse {
                    mut http_status,
                    mut headers,
                    mut body,
                    mut body_base64,
                    mut grpc_status,
                    mut grpc_payload,
                    mut grpc_payload_base64,
                    mut delay_ms,
                } => {
                    if let Some(code) = create_args.http_status {
                        http_status = Some(code);
                    }
                    if !parsed_headers.is_empty() {
                        headers.extend(parsed_headers);
                    }
                    if let Some(b) = resolved_body {
                        body = Some(b);
                    }
                    if create_args.body_base64 {
                        body_base64 = true;
                    }
                    if let Some(gs) = create_args.grpc_status.clone() {
                        grpc_status = Some(gs);
                    }
                    if let Some(gp) = create_args.grpc_payload.clone() {
                        grpc_payload = Some(gp);
                    }
                    if create_args.grpc_payload_base64 {
                        grpc_payload_base64 = true;
                    }
                    if let Some(ms) = create_args.delay_ms {
                        delay_ms = Some(ms);
                    }
                    FaultAction::ReplayResponse {
                        http_status,
                        headers,
                        body,
                        body_base64,
                        grpc_status,
                        grpc_payload,
                        grpc_payload_base64,
                        delay_ms,
                    }
                }
                other => {
                    if has_replay_flags {
                        bail!(
                            "replay response flags (--http-status, --header, --body, --grpc-status, --grpc-payload, --delay-ms) cannot be combined with non-replay --action '{raw_action}'"
                        );
                    }
                    other
                }
            }
        }
        None => FaultAction::ReplayResponse {
            http_status: create_args.http_status,
            headers: parsed_headers,
            body: resolved_body,
            body_base64: create_args.body_base64,
            grpc_status: create_args.grpc_status.clone(),
            grpc_payload: create_args.grpc_payload.clone(),
            grpc_payload_base64: create_args.grpc_payload_base64,
            delay_ms: create_args.delay_ms,
        },
    };

    let rule = FaultRule {
        boundary,
        authority: create_args
            .authority
            .as_deref()
            .and_then(non_empty_trimmed),
        path_or_method: create_args.path.as_deref().and_then(non_empty_trimmed),
        nth_call: create_args.nth_call,
        seed: create_args.seed,
        action,
    };

    let spec = FaultSpecV1 {
        schema_version: FAULT_SPEC_SCHEMA_VERSION.to_string(),
        description: create_args
            .description
            .as_deref()
            .and_then(non_empty_trimmed),
        rules: vec![rule],
    };
    spec.validate()?;

    let out_path = create_args.out.as_deref().or(top_out);
    if let Some(path) = out_path {
        spec.write_to_file(path)?;
    }

    let json_mode = create_args.json || top_json;
    let next = build_fault_spec_next_pointers(&spec, out_path, None);
    emit_fault_spec_output(&spec, out_path, &next, json_mode, out)?;
    Ok(0)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecordedCallEntry {
    #[serde(default)]
    boundary: Option<String>,
    #[serde(default)]
    authority: Option<String>,
    #[serde(default, alias = "path_or_method", alias = "path")]
    path_or_method: Option<String>,
    #[serde(default, alias = "nth_call")]
    nth_call: Option<u32>,
    #[serde(default)]
    seed: Option<u64>,
    #[serde(default, alias = "http_status", alias = "status")]
    http_status: Option<u16>,
    #[serde(default)]
    headers: Option<BTreeMap<String, String>>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default, alias = "body_base64")]
    body_base64: bool,
    #[serde(default, alias = "grpc_status")]
    grpc_status: Option<String>,
    #[serde(default, alias = "grpc_payload")]
    grpc_payload: Option<String>,
    #[serde(default, alias = "grpc_payload_base64")]
    grpc_payload_base64: bool,
    #[serde(default, alias = "delay_ms")]
    delay_ms: Option<u64>,
}

impl RecordedCallEntry {
    fn into_fault_rule(self) -> Result<FaultRule> {
        let boundary = match self.boundary.as_deref() {
            Some(raw) => FaultBoundary::from_str_name(raw).ok_or_else(|| {
                anyhow::anyhow!("unsupported recorded boundary '{raw}' (expected http, grpc, socket, or any)")
            })?,
            None => {
                if self.grpc_status.is_some() || self.grpc_payload.is_some() {
                    FaultBoundary::Grpc
                } else {
                    FaultBoundary::Http
                }
            }
        };

        Ok(FaultRule {
            boundary,
            authority: self.authority.as_deref().and_then(non_empty_trimmed),
            path_or_method: self.path_or_method.as_deref().and_then(non_empty_trimmed),
            nth_call: self.nth_call,
            seed: self.seed,
            action: FaultAction::ReplayResponse {
                http_status: self.http_status,
                headers: self.headers.unwrap_or_default(),
                body: self.body,
                body_base64: self.body_base64,
                grpc_status: self.grpc_status,
                grpc_payload: self.grpc_payload,
                grpc_payload_base64: self.grpc_payload_base64,
                delay_ms: self.delay_ms,
            },
        })
    }
}

fn parse_recording_entries(raw: &str, path: &Path) -> Result<Vec<Value>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("recording file {} is empty", path.display());
    }

    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        return match val {
            Value::Array(items) => Ok(items),
            Value::Object(mut obj) => {
                for key in ["calls", "entries", "recordings"] {
                    if let Some(inner) = obj.remove(key) {
                        return match inner {
                            Value::Array(items) => Ok(items),
                            _ => bail!(
                                "expected '{key}' to be a JSON array in recording file {}",
                                path.display()
                            ),
                        };
                    }
                }
                Ok(vec![Value::Object(obj)])
            }
            _ => bail!(
                "expected a JSON array, {{calls|entries|recordings}} object, or JSONL in {}",
                path.display()
            ),
        };
    }

    let mut entries = Vec::new();
    for (idx, raw_line) in raw.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let val: Value = serde_json::from_str(line).with_context(|| {
            format!(
                "failed to parse JSONL line {} in recording file {}",
                idx + 1,
                path.display()
            )
        })?;
        entries.push(val);
    }
    if entries.is_empty() {
        bail!("recording file {} contains no recorded calls", path.display());
    }
    Ok(entries)
}

fn execute_fault_spec_from_recording(
    rec_args: &FaultSpecFromRecordingArgs,
    top_out: Option<&Path>,
    top_json: bool,
    out: &mut impl Write,
) -> Result<i32> {
    let raw = fs::read_to_string(&rec_args.path).with_context(|| {
        format!(
            "failed to read recording file {}",
            rec_args.path.display()
        )
    })?;
    let raw_entries = parse_recording_entries(&raw, &rec_args.path)?;

    let mut rules = Vec::with_capacity(raw_entries.len());
    for (idx, entry_val) in raw_entries.into_iter().enumerate() {
        let entry: RecordedCallEntry = serde_json::from_value(entry_val).with_context(|| {
            format!(
                "invalid recorded call entry at index {idx} in {}",
                rec_args.path.display()
            )
        })?;
        rules.push(entry.into_fault_rule()?);
    }

    let spec = FaultSpecV1 {
        schema_version: FAULT_SPEC_SCHEMA_VERSION.to_string(),
        description: None,
        rules,
    };
    spec.validate()?;

    let out_path = rec_args.out.as_deref().or(top_out);
    if let Some(path) = out_path {
        spec.write_to_file(path)?;
    }

    let json_mode = rec_args.json || top_json;
    let next = build_fault_spec_next_pointers(&spec, out_path, None);
    emit_fault_spec_output(&spec, out_path, &next, json_mode, out)?;
    Ok(0)
}

fn execute_fault_spec_with_io(
    args: &FaultSpecArgs,
    stdin_override: Option<&str>,
    out: &mut impl Write,
) -> Result<i32> {
    match args.subcommand.as_ref() {
        Some(FaultSpecSubcommand::Verify(verify_args)) => {
            return execute_fault_spec_verify(verify_args, args.json, out);
        }
        Some(FaultSpecSubcommand::Create(create_args)) => {
            return execute_fault_spec_create(
                create_args,
                args.out.as_deref(),
                args.json,
                out,
            );
        }
        Some(FaultSpecSubcommand::FromRecording(rec_args)) => {
            return execute_fault_spec_from_recording(
                rec_args,
                args.out.as_deref(),
                args.json,
                out,
            );
        }
        None => {}
    }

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
            subcommand: None,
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
        assert!(parsed.args.subcommand.is_none());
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
            subcommand: None,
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
            subcommand: None,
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

    #[derive(Parser)]
    struct WrapCli {
        #[command(flatten)]
        args: FaultSpecArgs,
    }

    #[test]
    fn fault_spec_verify_target_not_reached_reports_warning_and_prerequisites() {
        let dir = tempdir().unwrap();
        let run_dir = dir.path().join("run-1");
        fs::create_dir_all(&run_dir).unwrap();

        let spec_path = dir.path().join("fault-spec.json");
        let spec = FaultSpecV1 {
            schema_version: FAULT_SPEC_SCHEMA_VERSION.to_string(),
            description: None,
            rules: vec![FaultRule {
                boundary: FaultBoundary::Http,
                authority: Some("api.example.com".to_string()),
                path_or_method: Some("/v1/orders".to_string()),
                nth_call: Some(1),
                seed: None,
                action: FaultAction::StatusCode {
                    code: "503".to_string(),
                },
            }],
        };
        spec.write_to_file(&spec_path).unwrap();

        // Missing fault-telemetry.json should default to FaultTelemetry::default(),
        // while manifest.json indicates outcome failed.
        fs::write(
            run_dir.join("manifest.json"),
            r#"{"outcome":"FAILED","exitCode":1}"#,
        )
        .unwrap();
        fs::write(
            run_dir.join("output.log"),
            "\
java.net.UnknownHostException: discovery.internal
org.apache.kafka.common.errors.TimeoutException: Failed to update metadata after 60000 ms for broker kafka:9092
",
        )
        .unwrap();

        // JSON mode
        let parsed_json = WrapCli::try_parse_from([
            "fault-spec",
            "verify",
            run_dir.to_str().unwrap(),
            "--spec",
            spec_path.to_str().unwrap(),
            "--json",
        ])
        .unwrap();
        let mut json_buf = Vec::new();
        let code_json = execute_fault_spec_with_io(&parsed_json.args, None, &mut json_buf).unwrap();
        assert_eq!(code_json, 1);

        let val: Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(val["configured"], true);
        assert_eq!(val["telemetryFound"], false);
        assert_eq!(val["targetCallReached"], false);
        assert_eq!(val["faultMatched"], false);
        assert_eq!(val["faultInjected"], false);
        assert_eq!(val["outcomeFailed"], true);
        assert_eq!(val["verdict"], "target_not_reached");
        assert_eq!(val["isValidFaultRepro"], false);
        assert!(val["warning"].as_str().unwrap().contains("NOT a fault reproduction"));
        let prereqs = val["missingPrerequisites"].as_array().unwrap();
        assert_eq!(prereqs.len(), 2);
        assert_eq!(prereqs[0]["kind"], "service_discovery");
        assert_eq!(prereqs[0]["serviceHint"], "discovery.internal");
        assert_eq!(prereqs[0]["occurredBeforeTargetCall"], true);
        assert_eq!(prereqs[1]["kind"], "message_broker");
        assert_eq!(prereqs[1]["serviceHint"], "kafka:9092");
        assert_eq!(prereqs[1]["occurredBeforeTargetCall"], true);
        assert!(!val["next"].as_array().unwrap().is_empty());

        // Text mode
        let parsed_text = WrapCli::try_parse_from([
            "fault-spec",
            "verify",
            run_dir.to_str().unwrap(),
            "--spec",
            spec_path.to_str().unwrap(),
        ])
        .unwrap();
        let mut text_buf = Vec::new();
        let code_text = execute_fault_spec_with_io(&parsed_text.args, None, &mut text_buf).unwrap();
        assert_eq!(code_text, 1);

        let txt = String::from_utf8(text_buf).unwrap();
        assert!(txt.contains("verdict: target_not_reached"));
        assert!(txt.contains("target_call_reached: false"));
        assert!(txt.contains("fault_matched: false"));
        assert!(txt.contains("fault_injected: false"));
        assert!(txt.contains("warning: Fault spec was registered"));
        assert!(txt.contains("matched_rules: none"));
        assert!(txt.contains("observed_calls: none"));
        assert!(txt.contains("kind=service_discovery service_hint=discovery.internal occurred_before_target_call=true"));
        assert!(txt.contains("kind=message_broker service_hint=kafka:9092 occurred_before_target_call=true"));
        assert!(txt.contains("suggested_fix:"));
        assert!(txt.contains("replay_spec_snippet:"));
        assert!(txt.contains("next: "));
    }

    #[test]
    fn fault_spec_verify_all_three_true_returns_zero() {
        let dir = tempdir().unwrap();
        let run_dir = dir.path().join("run-ok");
        fs::create_dir_all(&run_dir).unwrap();

        let telemetry = FaultTelemetry {
            configured: true,
            rule_count: 1,
            target_call_reached: true,
            target_call_count: 2,
            fault_matched: true,
            fault_match_count: 1,
            fault_injected: true,
            fault_inject_count: 1,
            matched_rules: vec!["http:api.example.com:/v1/orders:1=status_code:503".to_string()],
            observed_calls: vec![
                "http api.example.com /v1/orders".to_string(),
                "http api.example.com /v1/health".to_string(),
            ],
        };
        fs::write(
            run_dir.join(rewind_core::fault_spec::FAULT_TELEMETRY_FILENAME),
            serde_json::to_string_pretty(&telemetry).unwrap(),
        )
        .unwrap();

        let parsed = WrapCli::try_parse_from([
            "fault-spec",
            "--json",
            "verify",
            run_dir.to_str().unwrap(),
            "--outcome-failed",
        ])
        .unwrap();
        let mut buf = Vec::new();
        let code = execute_fault_spec_with_io(&parsed.args, None, &mut buf).unwrap();
        assert_eq!(code, 0);

        let val: Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(val["configured"], true);
        assert_eq!(val["telemetryFound"], true);
        assert_eq!(val["targetCallReached"], true);
        assert_eq!(val["faultMatched"], true);
        assert_eq!(val["faultInjected"], true);
        assert_eq!(val["outcomeFailed"], true);
        assert_eq!(val["verdict"], "fault_injected");
        assert_eq!(val["isValidFaultRepro"], true);
        assert!(val.get("warning").is_none());
        assert_eq!(val["matchedRules"].as_array().unwrap().len(), 1);
        assert_eq!(val["observedCalls"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn fault_spec_verify_target_reached_not_matched_and_not_configured_exit_codes() {
        let dir = tempdir().unwrap();

        // TargetReachedNotMatched -> exit 1
        let run_not_matched = dir.path().join("run-unmatched");
        fs::create_dir_all(&run_not_matched).unwrap();
        let telemetry = FaultTelemetry {
            configured: true,
            rule_count: 1,
            target_call_reached: true,
            target_call_count: 1,
            fault_matched: false,
            fault_match_count: 0,
            fault_injected: false,
            fault_inject_count: 0,
            matched_rules: Vec::new(),
            observed_calls: vec!["http other.example.com /v2/ping".to_string()],
        };
        fs::write(
            run_not_matched.join(rewind_core::fault_spec::FAULT_TELEMETRY_FILENAME),
            serde_json::to_string(&telemetry).unwrap(),
        )
        .unwrap();
        let parsed = WrapCli::try_parse_from([
            "fault-spec",
            "verify",
            run_not_matched.to_str().unwrap(),
        ])
        .unwrap();
        let mut buf = Vec::new();
        let code = execute_fault_spec_with_io(&parsed.args, None, &mut buf).unwrap();
        assert_eq!(code, 1);
        let txt = String::from_utf8(buf).unwrap();
        assert!(txt.contains("verdict: target_reached_not_matched"));
        assert!(txt.contains("observed_calls: http other.example.com /v2/ping"));

        // NotConfigured -> exit 0
        let run_unconfigured = dir.path().join("run-unconfigured");
        fs::create_dir_all(&run_unconfigured).unwrap();
        let parsed_nc = WrapCli::try_parse_from([
            "fault-spec",
            "verify",
            run_unconfigured.to_str().unwrap(),
        ])
        .unwrap();
        let mut buf_nc = Vec::new();
        let code_nc = execute_fault_spec_with_io(&parsed_nc.args, None, &mut buf_nc).unwrap();
        assert_eq!(code_nc, 0);
        assert!(String::from_utf8(buf_nc)
            .unwrap()
            .contains("verdict: not_configured"));
    }

    #[test]
    fn fault_spec_verify_reads_outcome_failed_from_run_json_over_manifest() {
        let dir = tempdir().unwrap();

        // Real run.json with status="fail", exitCode=1, failure={...} and an InputManifest manifest.json
        // (which has no outcome/exitCode keys) should infer outcomeFailed=true.
        let run_fail = dir.path().join("run-json-fail");
        fs::create_dir_all(&run_fail).unwrap();
        fs::write(
            run_fail.join("manifest.json"),
            r#"{"schemaVersion":"rewind-manifest/v1","clockReads":0,"entropyReads":0}"#,
        )
        .unwrap();
        fs::write(
            run_fail.join("run.json"),
            r#"{"status":"fail","exitCode":1,"failure":{"kind":"assertion","message":"503"}}"#,
        )
        .unwrap();
        let telemetry = FaultTelemetry {
            configured: true,
            rule_count: 1,
            target_call_reached: true,
            target_call_count: 1,
            fault_matched: true,
            fault_match_count: 1,
            fault_injected: true,
            fault_inject_count: 1,
            matched_rules: vec!["http:api.example.com:/v1/orders:1=status_code:503".to_string()],
            observed_calls: vec!["http api.example.com /v1/orders".to_string()],
        };
        fs::write(
            run_fail.join(rewind_core::fault_spec::FAULT_TELEMETRY_FILENAME),
            serde_json::to_string(&telemetry).unwrap(),
        )
        .unwrap();

        let parsed = WrapCli::try_parse_from([
            "fault-spec",
            "--json",
            "verify",
            run_fail.to_str().unwrap(),
        ])
        .unwrap();
        let mut buf = Vec::new();
        let code = execute_fault_spec_with_io(&parsed.args, None, &mut buf).unwrap();
        assert_eq!(code, 0);
        let val: Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(val["outcomeFailed"], true);
        assert_eq!(val["verdict"], "fault_injected");
        assert_eq!(val["isValidFaultRepro"], true);

        // Passing run.json takes precedence even if a legacy manifest.json had outcome=FAILED.
        let run_pass = dir.path().join("run-json-pass");
        fs::create_dir_all(&run_pass).unwrap();
        fs::write(
            run_pass.join("manifest.json"),
            r#"{"outcome":"FAILED","exitCode":1}"#,
        )
        .unwrap();
        fs::write(
            run_pass.join("run.json"),
            r#"{"status":"pass","exitCode":0,"failure":null}"#,
        )
        .unwrap();
        assert!(!infer_outcome_failed_from_run_dir(&run_pass).unwrap());
    }

    #[test]
    fn fault_spec_create_replay_response_http_and_grpc() {
        let dir = tempdir().unwrap();
        let http_out = dir.path().join("http-replay.json");
        let body_file = dir.path().join("body.json");
        fs::write(&body_file, r#"{"access_token":"tok123"}"#).unwrap();

        let parsed_http = WrapCli::try_parse_from([
            "fault-spec",
            "create",
            "--boundary",
            "http",
            "--authority",
            "auth.example.com:8443",
            "--path",
            "/oauth/token",
            "--nth-call",
            "1",
            "--seed",
            "42",
            "--http-status",
            "200",
            "--header",
            "Content-Type: application/json",
            "--header",
            "X-Custom=abc",
            "--body-file",
            body_file.to_str().unwrap(),
            "--delay-ms",
            "15",
            "--description",
            "stub auth token endpoint",
            "--out",
            http_out.to_str().unwrap(),
            "--json",
        ])
        .unwrap();
        let mut http_buf = Vec::new();
        let http_code = execute_fault_spec_with_io(&parsed_http.args, None, &mut http_buf).unwrap();
        assert_eq!(http_code, 0);

        let http_val: Value = serde_json::from_slice(&http_buf).unwrap();
        assert_eq!(http_val["schemaVersion"], FAULT_SPEC_SCHEMA_VERSION);
        assert_eq!(http_val["outPath"], http_out.to_string_lossy().as_ref());
        assert_eq!(http_val["description"], "stub auth token endpoint");
        let rule = &http_val["rules"][0];
        assert_eq!(rule["boundary"], "http");
        assert_eq!(rule["authority"], "auth.example.com:8443");
        assert_eq!(rule["pathOrMethod"], "/oauth/token");
        assert_eq!(rule["nthCall"], 1);
        assert_eq!(rule["seed"], 42);
        assert_eq!(rule["action"]["kind"], "replay_response");
        assert_eq!(rule["action"]["httpStatus"], 200);
        assert_eq!(rule["action"]["headers"]["Content-Type"], "application/json");
        assert_eq!(rule["action"]["headers"]["X-Custom"], "abc");
        assert_eq!(rule["action"]["body"], r#"{"access_token":"tok123"}"#);
        assert_eq!(rule["action"]["delayMs"], 15);

        let roundtrip = FaultSpecV1::read_from_file(&http_out).unwrap();
        assert_eq!(roundtrip.rules.len(), 1);
        assert_eq!(roundtrip.rules[0].boundary, FaultBoundary::Http);

        // gRPC replay_response
        let grpc_out = dir.path().join("grpc-replay.json");
        let parsed_grpc = WrapCli::try_parse_from([
            "fault-spec",
            "create",
            "--boundary",
            "grpc",
            "--authority",
            "users.internal:9090",
            "--path",
            "/pkg.UserService/GetUser",
            "--grpc-status",
            "OK",
            "--grpc-payload",
            "eyJpZCI6MX0=",
            "--grpc-payload-base64",
            "--out",
            grpc_out.to_str().unwrap(),
            "--json",
        ])
        .unwrap();
        let mut grpc_buf = Vec::new();
        let grpc_code = execute_fault_spec_with_io(&parsed_grpc.args, None, &mut grpc_buf).unwrap();
        assert_eq!(grpc_code, 0);

        let grpc_roundtrip = FaultSpecV1::read_from_file(&grpc_out).unwrap();
        assert_eq!(grpc_roundtrip.rules.len(), 1);
        assert_eq!(grpc_roundtrip.rules[0].boundary, FaultBoundary::Grpc);
        assert_eq!(
            grpc_roundtrip.rules[0].action,
            FaultAction::ReplayResponse {
                http_status: None,
                headers: BTreeMap::new(),
                body: None,
                body_base64: false,
                grpc_status: Some("OK".to_string()),
                grpc_payload: Some("eyJpZCI6MX0=".to_string()),
                grpc_payload_base64: true,
                delay_ms: None,
            }
        );
    }

    #[test]
    fn fault_spec_from_recording_json_array_and_jsonl() {
        let dir = tempdir().unwrap();

        // 1. JSON array with camelCase fields
        let array_path = dir.path().join("recorded-array.json");
        let array_out = dir.path().join("from-array-spec.json");
        fs::write(
            &array_path,
            serde_json::to_string_pretty(&serde_json::json!([
                {
                    "boundary": "http",
                    "authority": "api.example.com",
                    "pathOrMethod": "/v1/orders",
                    "httpStatus": 200,
                    "headers": { "content-type": "application/json" },
                    "body": "{\"ok\":true}",
                    "delayMs": 10,
                    "nthCall": 1
                },
                {
                    "boundary": "grpc",
                    "authority": "grpc.example.com:9090",
                    "pathOrMethod": "/pkg.Svc/Call",
                    "grpcStatus": "OK",
                    "grpcPayload": "{\"items\":[]}",
                    "nthCall": 2
                }
            ]))
            .unwrap(),
        )
        .unwrap();

        let parsed_array = WrapCli::try_parse_from([
            "fault-spec",
            "from-recording",
            array_path.to_str().unwrap(),
            "--out",
            array_out.to_str().unwrap(),
            "--json",
        ])
        .unwrap();
        let mut array_buf = Vec::new();
        let code_array =
            execute_fault_spec_with_io(&parsed_array.args, None, &mut array_buf).unwrap();
        assert_eq!(code_array, 0);

        let array_spec = FaultSpecV1::read_from_file(&array_out).unwrap();
        assert_eq!(array_spec.rules.len(), 2);
        assert_eq!(array_spec.rules[0].boundary, FaultBoundary::Http);
        assert_eq!(array_spec.rules[0].nth_call, Some(1));
        assert_eq!(array_spec.rules[1].boundary, FaultBoundary::Grpc);
        assert_eq!(array_spec.rules[1].nth_call, Some(2));

        // 2. JSONL with snake_case keys
        let jsonl_path = dir.path().join("recorded.jsonl");
        fs::write(
            &jsonl_path,
            concat!(
                r#"{"boundary":"http","authority":"auth.internal","path_or_method":"/token","http_status":200,"body":"e30=","body_base64":true,"delay_ms":5,"nth_call":1}"#,
                "\n\n",
                r#"{"boundary":"grpc","authority":"db.internal:50051","path_or_method":"/db.Store/Get","grpc_status":"NOT_FOUND","grpc_payload":"e30=","grpc_payload_base64":true}"#,
                "\n"
            ),
        )
        .unwrap();

        let parsed_jsonl = WrapCli::try_parse_from([
            "fault-spec",
            "from-recording",
            jsonl_path.to_str().unwrap(),
            "--json",
        ])
        .unwrap();
        let mut jsonl_buf = Vec::new();
        let code_jsonl =
            execute_fault_spec_with_io(&parsed_jsonl.args, None, &mut jsonl_buf).unwrap();
        assert_eq!(code_jsonl, 0);

        let jsonl_val: Value = serde_json::from_slice(&jsonl_buf).unwrap();
        let rules = jsonl_val["rules"].as_array().unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0]["pathOrMethod"], "/token");
        assert_eq!(rules[0]["action"]["httpStatus"], 200);
        assert_eq!(rules[0]["action"]["bodyBase64"], true);
        assert_eq!(rules[0]["action"]["delayMs"], 5);
        assert_eq!(rules[1]["boundary"], "grpc");
        assert_eq!(rules[1]["action"]["grpcStatus"], "NOT_FOUND");
        assert_eq!(rules[1]["action"]["grpcPayloadBase64"], true);

        // 3. Wrapped object `{ "calls": [...] }`
        let wrapped_path = dir.path().join("wrapped.json");
        fs::write(
            &wrapped_path,
            r#"{"calls":[{"authority":"svc.local","path":"/health","httpStatus":204}]}"#,
        )
        .unwrap();
        let parsed_wrapped = WrapCli::try_parse_from([
            "fault-spec",
            "from-recording",
            wrapped_path.to_str().unwrap(),
            "--json",
        ])
        .unwrap();
        let mut wrapped_buf = Vec::new();
        execute_fault_spec_with_io(&parsed_wrapped.args, None, &mut wrapped_buf).unwrap();
        let wrapped_val: Value = serde_json::from_slice(&wrapped_buf).unwrap();
        assert_eq!(wrapped_val["rules"].as_array().unwrap().len(), 1);
        assert_eq!(wrapped_val["rules"][0]["action"]["httpStatus"], 204);
    }
}
