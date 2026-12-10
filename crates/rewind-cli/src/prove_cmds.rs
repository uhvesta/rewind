//! Counterfactual causal proof (`rewind prove`, `rewind prove-build`) CLI handlers.

use crate::commands::RuntimeChoice;
use crate::pointers::{attach_next_json, print_next_pointers, shell_quote_arg, store_flag};
use anyhow::{bail, Context, Result};
use clap::{Args, ValueEnum};
use rewind_cli_common::commands::{
    flush_ignoring_broken_pipe, write_line_ignoring_broken_pipe, CliBackend,
};
use rewind_core::prove::{
    prove_auto, prove_build_causation, prove_env_causation, prove_perturbation_causation,
    prove_schedule_causation, verify_proof, CausalProof, ProofVerdict, ProveBuildConfig,
    ProveConfig,
};
use rewind_core::runner::WorkerAdapter;
use rewind_core::schema::{RunRecord, RuntimeKind};
use rewind_core::store::resolve_store_for_run;
use rewindjvm_cli::{JvmBackend, JvmCliExtra};
use rewindpy_cli::{PythonBackend, PythonCliExtra};
use serde_json::Value;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Proof strategy mode for `rewind prove`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub enum ProveModeArg {
    /// Automatically choose perturbation -> env/input -> schedule causation.
    #[default]
    Auto,
    /// Prove counterfactual single-step schedule causation (`PROVEN_CAUSAL`).
    Schedule,
    /// Prove counterfactual single-perturbation causation (`PROVEN_PERTURBATION_CAUSAL`).
    Perturbation,
    /// Prove counterfactual environment/input causation (`PROVEN_INPUT_CAUSAL`).
    Env,
}

/// CLI arguments for `rewind prove`.
#[derive(Clone, Debug, Args)]
pub struct ProveArgs {
    /// Failing run ID to prove (or reference run ID when verifying a runtime proof).
    #[arg(value_name = "RUN_ID", required_unless_present = "verify")]
    pub run_id: Option<String>,

    /// Proof mode (`auto`, `schedule`, `perturbation`, or `env`).
    #[arg(long, value_enum, default_value_t = ProveModeArg::Auto)]
    pub mode: ProveModeArg,

    /// Verify an existing `rewind-proof/v1` JSON file against the current code or build.
    #[arg(long, value_name = "PROOF_JSON")]
    pub verify: Option<PathBuf>,

    /// Optional explicit output path for the generated or verified `proof.json`.
    #[arg(long, value_name = "PATH")]
    pub out: Option<PathBuf>,

    /// Maximum counterfactual probes to execute before returning `INCONCLUSIVE`.
    #[arg(long, default_value_t = 64, value_name = "N")]
    pub max_probes: usize,

    /// Target runtime override (`auto`, `jvm`, or `python`).
    #[arg(long, value_enum, default_value_t = RuntimeChoice::Auto)]
    pub runtime: RuntimeChoice,

    /// Override Rewind run store directory.
    #[arg(long, value_name = "PATH")]
    pub store: Option<PathBuf>,

    /// Emit machine-readable JSON (`rewind-proof/v1`) including `"next"` pointers.
    #[arg(long)]
    pub json: bool,

    /// JVM runtime options when proving or verifying a JVM run.
    #[command(flatten)]
    pub jvm: JvmCliExtra,

    /// Python runtime options when proving or verifying a Python run.
    #[command(flatten)]
    pub python: PythonCliExtra,
}

/// CLI arguments for `rewind prove-build`.
#[derive(Clone, Debug, Args)]
pub struct ProveBuildArgs {
    /// Gradle project root directory containing `./gradlew`.
    #[arg(long, default_value = ".", value_name = "PATH")]
    pub dir: PathBuf,

    /// Comma-separated known passing task order (`:a,:b,:c`).
    #[arg(long, value_delimiter = ',', value_name = "T1,T2,...")]
    pub passing_order: Option<Vec<String>>,

    /// Comma-separated known failing task order (`:c,:b,:a`).
    #[arg(long, value_delimiter = ',', value_name = "T1,T2,...")]
    pub failing_order: Option<Vec<String>>,

    /// Base seed used when discovering task orders via `check-build`.
    #[arg(long, value_name = "U64")]
    pub task_order_seed: Option<u64>,

    /// Number of task-order seeds to search if passing/failing orders are omitted.
    #[arg(long, default_value_t = 10, value_name = "N")]
    pub seeds: u64,

    /// Build output files to SHA-256 hash when detecting silent output divergence.
    #[arg(long = "output-file", value_name = "PATH")]
    pub output_file: Vec<String>,

    /// Extra arguments forwarded to `./gradlew`.
    #[arg(long = "gradle-arg", value_name = "ARG")]
    pub gradle_arg: Vec<String>,

    /// Maximum bisection probes to execute against `./gradlew`.
    #[arg(long, default_value_t = 64, value_name = "N")]
    pub max_probes: usize,

    /// Optional explicit output path for the `rewind-proof/v1` JSON file.
    #[arg(long, value_name = "PATH")]
    pub out: Option<PathBuf>,

    /// Emit machine-readable JSON (`rewind-proof/v1`) including `"next"` pointers.
    #[arg(long)]
    pub json: bool,

    /// Gradle tasks to prove (`:sub-a:gen :sub-b:use` or `check`).
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, value_name = "TASKS")]
    pub tasks: Vec<String>,
}

fn resolve_adapter(
    choice: RuntimeChoice,
    rec: &RunRecord,
    jvm: &JvmCliExtra,
    python: &PythonCliExtra,
) -> Result<Box<dyn WorkerAdapter>> {
    let runtime = match choice {
        RuntimeChoice::Auto => rec.runtime,
        RuntimeChoice::Jvm => RuntimeKind::Jvm,
        RuntimeChoice::Python => RuntimeKind::Python,
    };
    let (adapter, _, _) = match runtime {
        RuntimeKind::Jvm => JvmBackend { extra: jvm.clone() }.resolve_for_existing(rec)?,
        RuntimeKind::Python => PythonBackend {
            extra: python.clone(),
        }
        .resolve_for_existing(rec)?,
    };
    Ok(adapter)
}

fn normalize_task_order(order: &Option<Vec<String>>) -> Option<Vec<String>> {
    let cleaned: Vec<String> = order
        .as_ref()?
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

fn build_check_build_next(dir: &Path, tasks: &[String]) -> String {
    let dir_arg = shell_quote_arg(&dir.to_string_lossy());
    if tasks.is_empty() {
        format!("rewind check-build --dir {dir_arg} --seeds 10")
    } else {
        let quoted_tasks: Vec<String> = tasks.iter().map(|t| shell_quote_arg(t)).collect();
        format!(
            "rewind check-build --dir {dir_arg} --seeds 10 -- {}",
            quoted_tasks.join(" ")
        )
    }
}

/// Build actionable `next:` CLI commands for a `CausalProof`.
pub fn build_prove_next_pointers(
    proof: &CausalProof,
    proof_path: Option<&Path>,
    store: Option<&Path>,
) -> Vec<String> {
    let sflag = store_flag(store);
    let mut next = Vec::new();

    if let Some(ev) = &proof.build_evidence {
        let dir = Path::new(&ev.project_dir);
        let tasks = if !ev.tasks.is_empty() {
            ev.tasks.as_slice()
        } else {
            ev.pass_order.as_slice()
        };
        if proof.verdict.is_proven() {
            if let Some(p) = proof_path {
                next.push(format!(
                    "rewind prove --verify {}",
                    shell_quote_arg(&p.to_string_lossy())
                ));
            }
            next.push(format!(
                "rewind why-failed --dir {}",
                shell_quote_arg(&ev.project_dir)
            ));
        }
        next.push(build_check_build_next(dir, tasks));
        return next;
    }

    if proof.verdict.is_proven() {
        if let Some(p) = proof_path {
            next.push(format!(
                "rewind prove --verify {}{sflag}",
                shell_quote_arg(&p.to_string_lossy())
            ));
        }
        if let Some(pivot) = &proof.pivot {
            if let Some(rid) = proof
                .fail_twin
                .as_ref()
                .map(|t| t.run_id.as_str())
                .or(proof.original_run_id.as_deref())
            {
                next.push(format!(
                    "rewind where {rid} --step {}{sflag}",
                    pivot.step
                ));
            }
        }
        if let Some(target) = proof.target.as_deref().filter(|t| !t.trim().is_empty()) {
            next.push(format!(
                "rewind check --seeds 200 -- {}",
                shell_quote_arg(target)
            ));
        }
    } else if proof.verdict == ProofVerdict::Fixed {
        if let Some(target) = proof.target.as_deref().filter(|t| !t.trim().is_empty()) {
            next.push(format!(
                "rewind check --seeds 200 -- {}",
                shell_quote_arg(target)
            ));
        } else {
            next.push(format!("rewind ls{sflag}"));
        }
    } else {
        if let Some(rid) = proof.original_run_id.as_deref() {
            next.push(format!("rewind where {rid}{sflag}"));
        }
        next.push(format!("rewind ls{sflag}"));
    }

    next
}

fn build_prove_build_next_pointers(
    args: &ProveBuildArgs,
    proof: &CausalProof,
    proof_path: Option<&Path>,
) -> Vec<String> {
    let mut next = Vec::new();
    if let Some(p) = proof_path {
        next.push(format!(
            "rewind prove --verify {}",
            shell_quote_arg(&p.to_string_lossy())
        ));
    }
    let dir_arg = shell_quote_arg(&args.dir.to_string_lossy());
    next.push(format!("rewind why-failed --dir {dir_arg}"));

    let tasks = if !args.tasks.is_empty() {
        args.tasks.as_slice()
    } else if let Some(ev) = &proof.build_evidence {
        if !ev.tasks.is_empty() {
            ev.tasks.as_slice()
        } else {
            ev.pass_order.as_slice()
        }
    } else {
        &[]
    };
    next.push(build_check_build_next(&args.dir, tasks));
    next
}

fn format_twin_line(label: &str, twin: &rewind_core::prove::TwinRunSummary) -> String {
    let failure_note = twin
        .failure
        .as_ref()
        .map(|f| format!(" failure=[{}: {}]", f.kind, f.message))
        .unwrap_or_default();
    format!(
        "{label}: runId={} status={} steps={} eventHash={}{}",
        twin.run_id, twin.status, twin.steps, twin.event_hash, failure_note
    )
}

/// Format a [`CausalProof`] for human-readable terminal output.
pub fn render_proof_human(proof: &CausalProof, proof_path: Option<&Path>) -> String {
    let mut lines = Vec::new();
    lines.push(format!(
        "verdict={} causeKind={} minimalDiffSize={} commonPrefixSteps={} probesExecuted={}",
        proof.verdict,
        proof.cause_kind,
        proof.minimal_diff_size,
        proof.common_prefix_steps,
        proof.probes_executed
    ));
    lines.push(format!(
        "necessityProven={} sufficiencyProven={}",
        proof.necessity_proven, proof.sufficiency_proven
    ));
    lines.push(format!(
        "verification: passReplayedIdentical={} failReplayedIdentical={} prefixIdentical={}",
        proof.verification.pass_replayed_identical,
        proof.verification.fail_replayed_identical,
        proof.verification.prefix_identical
    ));

    if proof.original_run_id.is_some() || proof.target.is_some() || proof.seed.is_some() {
        let mut meta = Vec::new();
        if let Some(id) = &proof.original_run_id {
            meta.push(format!("originalRunId={id}"));
        }
        if let Some(target) = &proof.target {
            meta.push(format!("target={target}"));
        }
        if let Some(seed) = proof.seed {
            meta.push(format!("seed={seed}"));
        }
        lines.push(meta.join(" "));
    }

    if let Some(pass_twin) = &proof.pass_twin {
        lines.push(format_twin_line("passTwin", pass_twin));
    }
    if let Some(fail_twin) = &proof.fail_twin {
        lines.push(format_twin_line("failTwin", fail_twin));
    }

    if let Some(pivot) = &proof.pivot {
        lines.push(format!(
            "pivot: step={} pass={}(loc={}, op={}) fail={}(loc={}, op={})",
            pivot.step,
            pivot.pass_tid,
            pivot.pass_loc,
            pivot.pass_op,
            pivot.fail_tid,
            pivot.fail_loc,
            pivot.fail_op
        ));
    }

    if let Some(flipped) = &proof.flipped_order {
        lines.push(format!(
            "flippedOrder: resource={} first=[{}] second=[{}]",
            flipped.shared_resource, flipped.first_event, flipped.second_event
        ));
    }

    if let Some(factor) = &proof.factor {
        lines.push(format!(
            "factor: kind={} name={} passValue={} failValue={}",
            factor.kind, factor.name, factor.pass_value, factor.fail_value
        ));
    }

    if let Some(ev) = &proof.build_evidence {
        lines.push(format!("buildEvidence.projectDir: {}", ev.project_dir));
        if !ev.swapped_pair.0.is_empty() || !ev.swapped_pair.1.is_empty() {
            lines.push(format!(
                "buildEvidence.swappedPair: ({}, {})",
                ev.swapped_pair.0, ev.swapped_pair.1
            ));
        }
        lines.push(format!(
            "buildEvidence.passOrder: [{}]",
            ev.pass_order.join(", ")
        ));
        lines.push(format!(
            "buildEvidence.failOrder: [{}]",
            ev.fail_order.join(", ")
        ));
        if !ev.kotlin_fix.trim().is_empty() {
            lines.push(format!("kotlinFix:\n{}", ev.kotlin_fix));
        }
        if !ev.groovy_fix.trim().is_empty() {
            lines.push(format!("groovyFix:\n{}", ev.groovy_fix));
        }
        if !ev.inputs_fix.trim().is_empty() {
            lines.push(format!("inputsFix:\n{}", ev.inputs_fix));
        }
        if let Some(excerpt) = &ev.failure_excerpt {
            lines.push(format!("failureExcerpt: {excerpt}"));
        }
    }

    if !proof.minimal_events_diff.is_empty() {
        lines.push("minimalEventsDiff:".to_string());
        for row in &proof.minimal_events_diff {
            lines.push(format!(
                "  step={} identical={} pass={} fail={}",
                row.step,
                row.identical,
                row.pass_event.as_deref().unwrap_or("<none>"),
                row.fail_event.as_deref().unwrap_or("<none>")
            ));
        }
    }

    lines.push(format!("explanation: {}", proof.explanation));
    if let Some(path) = proof_path {
        lines.push(format!("proofPath: {}", path.display()));
    }

    lines.join("\n")
}

fn emit_proof_output(
    proof: &CausalProof,
    proof_path: Option<&Path>,
    next: &[String],
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json_mode {
        let mut val = attach_next_json(serde_json::to_value(proof)?, next.to_vec());
        if let Some(path) = proof_path {
            if let Value::Object(ref mut map) = val {
                map.insert(
                    "proofPath".to_string(),
                    Value::String(path.to_string_lossy().into_owned()),
                );
            }
        }
        write_line_ignoring_broken_pipe(
            out,
            format_args!("{}", serde_json::to_string_pretty(&val)?),
        )?;
        return flush_ignoring_broken_pipe(out);
    }

    let rendered = render_proof_human(proof, proof_path);
    for line in rendered.lines() {
        if !write_line_ignoring_broken_pipe(out, format_args!("{line}"))? {
            return flush_ignoring_broken_pipe(out);
        }
    }
    print_next_pointers(out, next)?;
    flush_ignoring_broken_pipe(out)
}

/// Handle `rewind prove`.
pub fn handle_prove(args: &ProveArgs) -> Result<i32> {
    if args.max_probes < 1 {
        bail!("prove requires --max-probes >= 1");
    }

    let stdout = std::io::stdout();
    let mut out = stdout.lock();

    if let Some(verify_path) = args.verify.as_deref() {
        let input_proof = CausalProof::read_proof_file(verify_path)?;
        let verified = if matches!(
            input_proof.verdict,
            ProofVerdict::Fixed | ProofVerdict::Inconclusive | ProofVerdict::ProvenBuildCausal
        ) || input_proof.build_evidence.is_some()
        {
            verify_proof(None, None, &input_proof, None)?
        } else {
            let ref_id = args
                .run_id
                .as_deref()
                .or(input_proof.original_run_id.as_deref())
                .or_else(|| input_proof.fail_twin.as_ref().map(|t| t.run_id.as_str()))
                .or_else(|| input_proof.pass_twin.as_ref().map(|t| t.run_id.as_str()))
                .context("proof has no run ID to resolve store; pass RUN_ID explicitly")?;
            let (store, rec, _, _) = resolve_store_for_run(ref_id, args.store.as_deref(), None)?;
            let adapter = resolve_adapter(args.runtime, &rec, &args.jvm, &args.python)?;
            verify_proof(Some(&store), Some(adapter.as_ref()), &input_proof, None)?
        };

        if let Some(out_path) = args.out.as_deref() {
            verified.write_proof_file(out_path)?;
        }

        let saved_path = args.out.as_deref();
        let next_proof_path = saved_path.or(Some(verify_path));
        let next = build_prove_next_pointers(&verified, next_proof_path, args.store.as_deref());
        emit_proof_output(&verified, saved_path, &next, args.json, &mut out)?;
        return Ok(if verified.verdict == ProofVerdict::Fixed {
            0
        } else {
            1
        });
    }

    let run_id = args
        .run_id
        .as_deref()
        .context("RUN_ID is required unless --verify is provided")?;
    let (store, rec, run_dir, _) = resolve_store_for_run(run_id, args.store.as_deref(), None)?;
    let adapter = resolve_adapter(args.runtime, &rec, &args.jvm, &args.python)?;
    let cfg = ProveConfig {
        max_probes: args.max_probes,
        out_path: args.out.clone(),
        record_branch_points: true,
        template_req: None,
    };

    let proof = match args.mode {
        ProveModeArg::Auto => prove_auto(&store, adapter.as_ref(), &rec.run_id, &cfg)?,
        ProveModeArg::Schedule => {
            prove_schedule_causation(&store, adapter.as_ref(), &rec.run_id, &cfg)?
        }
        ProveModeArg::Perturbation => {
            prove_perturbation_causation(&store, adapter.as_ref(), &rec.run_id, &cfg)?
        }
        ProveModeArg::Env => prove_env_causation(&store, adapter.as_ref(), &rec.run_id, &cfg)?,
    };

    let proof_path = args
        .out
        .clone()
        .unwrap_or_else(|| run_dir.join("proof.json"));
    if !proof_path.is_file() && (args.out.is_some() || proof.verdict != ProofVerdict::Inconclusive)
    {
        proof.write_proof_file(&proof_path)?;
    }
    let saved_path = proof_path.is_file().then_some(proof_path.as_path());
    let next = build_prove_next_pointers(&proof, saved_path, args.store.as_deref());
    emit_proof_output(&proof, saved_path, &next, args.json, &mut out)?;

    Ok(if proof.verdict != ProofVerdict::Inconclusive {
        0
    } else {
        1
    })
}

/// Handle `rewind prove-build`.
pub fn handle_prove_build(args: &ProveBuildArgs) -> Result<i32> {
    if args.max_probes < 1 {
        bail!("prove-build requires --max-probes >= 1");
    }

    let cfg = ProveBuildConfig {
        project_dir: args.dir.to_string_lossy().into_owned(),
        tasks: args.tasks.clone(),
        passing_order: normalize_task_order(&args.passing_order),
        failing_order: normalize_task_order(&args.failing_order),
        task_order_seed: args.task_order_seed,
        output_files: args.output_file.clone(),
        gradle_args: args.gradle_arg.clone(),
        check_seeds: args.seeds,
        max_probes: args.max_probes,
        out_path: args.out.clone(),
    };

    let proof = prove_build_causation(&cfg)?;
    let default_build_proof = args.dir.join("build/reports/rewind/proof.json");
    let proof_path = args
        .out
        .clone()
        .or_else(|| default_build_proof.is_file().then_some(default_build_proof));
    let next = build_prove_build_next_pointers(args, &proof, proof_path.as_deref());

    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    emit_proof_output(&proof, proof_path.as_deref(), &next, args.json, &mut out)?;

    Ok(if proof.verdict != ProofVerdict::Inconclusive {
        0
    } else {
        1
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rewind_core::prove::{
        BuildCausalEvidence, FactorIntervention, FlippedOrder, MinimalEventDiffRow, ProofPivot,
        ProofVerification, TwinRunSummary, PROOF_SCHEMA_VERSION,
    };
    use rewind_core::schema::RunStatus;
    use std::collections::BTreeMap;

    fn sample_schedule_proof() -> CausalProof {
        CausalProof {
            schema_version: PROOF_SCHEMA_VERSION.to_string(),
            verdict: ProofVerdict::ProvenCausal,
            cause_kind: "single_schedule_decision".to_string(),
            common_prefix_steps: 2,
            minimal_diff_size: 1,
            pivot: Some(ProofPivot {
                step: 2,
                pass_tid: "T1".to_string(),
                pass_loc: "race.py:10".to_string(),
                pass_op: "write".to_string(),
                fail_tid: "T0".to_string(),
                fail_loc: "race.py:20".to_string(),
                fail_op: "read".to_string(),
            }),
            flipped_order: Some(FlippedOrder {
                first_event: "T0 read counter".to_string(),
                second_event: "T1 write counter".to_string(),
                shared_resource: "counter".to_string(),
            }),
            minimal_events_diff: vec![MinimalEventDiffRow {
                step: 2,
                identical: false,
                pass_event: Some("T1 write".to_string()),
                fail_event: Some("T0 read".to_string()),
            }],
            pass_twin: Some(TwinRunSummary {
                run_id: "pass1234".to_string(),
                event_hash: "sha256:pass".to_string(),
                status: RunStatus::Pass,
                steps: 4,
                failure: None,
            }),
            fail_twin: Some(TwinRunSummary {
                run_id: "fail5678".to_string(),
                event_hash: "sha256:fail".to_string(),
                status: RunStatus::Fail,
                steps: 4,
                failure: None,
            }),
            necessity_proven: true,
            sufficiency_proven: true,
            verification: ProofVerification {
                pass_replayed_identical: true,
                fail_replayed_identical: true,
                prefix_identical: true,
            },
            explanation: "Flipping step 2 from T0 to T1 turns FAIL into PASS.".to_string(),
            original_run_id: Some("orig0001".to_string()),
            target: Some("race.py::test_race".to_string()),
            seed: Some(7),
            factor: None,
            build_evidence: None,
            probes_executed: 4,
        }
    }

    #[test]
    fn render_proof_human_displays_schedule_and_build_fields() {
        let proof = sample_schedule_proof();
        let text = render_proof_human(&proof, Some(Path::new("/tmp/proof.json")));
        for expected in [
            "verdict=PROVEN_CAUSAL",
            "causeKind=single_schedule_decision",
            "minimalDiffSize=1",
            "commonPrefixSteps=2",
            "necessityProven=true",
            "sufficiencyProven=true",
            "passTwin: runId=pass1234",
            "failTwin: runId=fail5678",
            "pivot: step=2",
            "flippedOrder: resource=counter",
            "minimalEventsDiff:",
            "verification: passReplayedIdentical=true",
            "explanation: Flipping step 2",
            "proofPath: /tmp/proof.json",
        ] {
            assert!(text.contains(expected), "missing `{expected}` in:\n{text}");
        }

        let build_proof = CausalProof {
            schema_version: PROOF_SCHEMA_VERSION.to_string(),
            verdict: ProofVerdict::ProvenBuildCausal,
            cause_kind: "adjacent_task_swap".to_string(),
            common_prefix_steps: 0,
            minimal_diff_size: 1,
            pivot: None,
            flipped_order: None,
            minimal_events_diff: Vec::new(),
            pass_twin: None,
            fail_twin: None,
            necessity_proven: true,
            sufficiency_proven: true,
            verification: ProofVerification::default(),
            explanation: "Swapping :a and :b fails.".to_string(),
            original_run_id: None,
            target: Some(":a :b".to_string()),
            seed: None,
            factor: Some(FactorIntervention {
                kind: "task_order".to_string(),
                name: "adjacent_swap".to_string(),
                pass_value: ":a,:b".to_string(),
                fail_value: ":b,:a".to_string(),
            }),
            build_evidence: Some(BuildCausalEvidence {
                project_dir: ".".to_string(),
                tasks: vec![":a".into(), ":b".into()],
                pass_order: vec![":a".into(), ":b".into()],
                fail_order: vec![":b".into(), ":a".into()],
                swapped_pair: (":a".into(), ":b".into()),
                kotlin_fix: "tasks.named(\":b\") { mustRunAfter(\":a\") }".into(),
                groovy_fix: "tasks.named(':b') { mustRunAfter(':a') }".into(),
                inputs_fix: "outputs.dir(...)".into(),
                pass_output_hashes: BTreeMap::new(),
                fail_output_hashes: BTreeMap::new(),
                failure_excerpt: Some("missing output".into()),
            }),
            probes_executed: 3,
        };
        let build_text = render_proof_human(&build_proof, None);
        for expected in [
            "verdict=PROVEN_BUILD_CAUSAL",
            "buildEvidence.swappedPair: (:a, :b)",
            "buildEvidence.passOrder: [:a, :b]",
            "buildEvidence.failOrder: [:b, :a]",
            "kotlinFix:",
            "groovyFix:",
            "inputsFix:",
            "factor: kind=task_order",
        ] {
            assert!(
                build_text.contains(expected),
                "missing `{expected}` in:\n{build_text}"
            );
        }
    }

    #[test]
    fn build_prove_next_pointers_covers_proven_fixed_and_inconclusive() {
        let mut proof = sample_schedule_proof();
        let next = build_prove_next_pointers(
            &proof,
            Some(Path::new("/tmp/proof.json")),
            Some(Path::new("/tmp/store")),
        );
        assert_eq!(
            next,
            vec![
                "rewind prove --verify /tmp/proof.json --store /tmp/store",
                "rewind where fail5678 --step 2 --store /tmp/store",
                "rewind check --seeds 200 -- race.py::test_race",
            ]
        );

        proof.verdict = ProofVerdict::Fixed;
        let fixed_next = build_prove_next_pointers(&proof, None, None);
        assert_eq!(
            fixed_next,
            vec!["rewind check --seeds 200 -- race.py::test_race"]
        );

        proof.verdict = ProofVerdict::Inconclusive;
        let inc_next = build_prove_next_pointers(&proof, None, Some(Path::new("/tmp/store")));
        assert_eq!(
            inc_next,
            vec![
                "rewind where orig0001 --store /tmp/store",
                "rewind ls --store /tmp/store",
            ]
        );
    }

    #[test]
    fn emit_proof_output_serializes_schema_and_next_json() {
        let proof = sample_schedule_proof();
        let next = build_prove_next_pointers(&proof, Some(Path::new("/tmp/proof.json")), None);
        let mut buf = Vec::new();
        emit_proof_output(&proof, Some(Path::new("/tmp/proof.json")), &next, true, &mut buf)
            .unwrap();
        let val: Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(val["schemaVersion"], "rewind-proof/v1");
        assert_eq!(val["verdict"], "PROVEN_CAUSAL");
        assert_eq!(val["minimalDiffSize"], 1);
        assert_eq!(val["proofPath"], "/tmp/proof.json");
        assert_eq!(val["next"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn normalize_task_order_trims_and_filters_empty() {
        assert_eq!(
            normalize_task_order(&Some(vec![" :a ".into(), "".into(), ":b".into()])),
            Some(vec![":a".into(), ":b".into()])
        );
        assert_eq!(normalize_task_order(&Some(vec!["  ".into()])), None);
        assert_eq!(normalize_task_order(&None), None);
    }
}
