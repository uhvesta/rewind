//! `rewind unleash` execution: resolves compiled test classes and their JVM classpath, runs
//! the core hunt (`rewind_core::unleash::hunt`) through a real JVM [`ProbeExecutor`], gates
//! the verified leads against the run store, and renders an actionable report.

use crate::pointers::{attach_next_json, print_next_pointers, shell_quote_arg};
use crate::search_cmds::{build_check_args, build_run_request_from_ctx};
use crate::wave3_cmds::UnleashArgs;
use anyhow::{Context, Result};
use rewind_cli_common::cli::{parse_duration_ns, CliStrategy};
use rewind_cli_common::commands::{
    flush_ignoring_broken_pipe, write_line_ignoring_broken_pipe, CliBackend,
};
use rewind_core::runner::{execute_single_run, RunRequest, WorkerAdapter};
use rewind_core::schema::{
    classify_outcome, RunRecord, StrategyKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE,
};
use rewind_core::store::{resolve_store_dir, RunStore};
use rewind_core::unleash::bytecode::{
    class_names_under, conventional_main_class_roots, conventional_test_class_roots,
    enumerate_test_classes, ClassFactsTable, ClassIndex, TestClassInfo,
};
use rewind_core::unleash::hunt::{
    arm_name, count_unresolved_failures, first_line, hunt_verdict_with_unresolved, parse_arm,
    plan_units, run_hunt, FlakeCategory, HuntConfig, HuntExecution, HuntResult, HuntVerdict,
    PlannedUnit, ProbeExecutor, ProbeOutcome, ProbeSpec, TestResult, UnconfirmedLead,
    UnprobedEntry, UNLEASH_ARMS,
};
use rewind_core::unleash::{
    build_verified_proof_report, discover_project, BuildSystemKind, DiscoveryManifest,
    FlakeCandidate, ProbeArm, PruneReport, TestRiskProfile, UnleashProofReport,
    PROOF_REPORT_SCHEMA_VERSION,
};
use rewindjvm_cli::{JvmBackend, JvmCliExtra};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

const MAX_STEPS: u64 = 100_000;
const TIMEOUT_VIRTUAL: &str = "30s";

// ---------------------------------------------------------------------------
// Real JVM executor
// ---------------------------------------------------------------------------

struct CwdGuard {
    prev: PathBuf,
}

impl CwdGuard {
    fn enter(dir: &Path) -> Result<Self> {
        let prev = std::env::current_dir().context("failed to read the current directory")?;
        std::env::set_current_dir(dir)
            .with_context(|| format!("failed to enter {}", dir.display()))?;
        Ok(Self { prev })
    }
}

impl Drop for CwdGuard {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.prev);
    }
}

fn apply_multi_worker_port_isolation(req: &mut RunRequest, jobs: usize, slot_idx: usize) {
    if jobs > 1 {
        req.port_isolation = true;
        let slot_base = 20_000u16.saturating_add(((slot_idx % 256) as u16).saturating_mul(128));
        req.port_range_base = Some(slot_base);
        req.port_range_size = Some(64);
    }
}

struct ModuleContext {
    adapter: Box<dyn WorkerAdapter>,
    base_req: RunRequest,
}

struct JvmProbeExecutor {
    store: RunStore,
    modules: BTreeMap<String, ModuleContext>,
    jobs: usize,
    start: Instant,
    time_budget_ms: u64,
}

fn build_probe_request(base: &RunRequest, spec: &ProbeSpec) -> RunRequest {
    let mut req = base.clone();
    req.target = spec.target_string();
    req.seed = spec.seed;
    req.strategy = spec.strategy.unwrap_or(StrategyKind::Pct);
    let mut p = spec.perturbations.clone();
    p.target_kind = base.perturbations.target_kind.clone();
    p.preempt_on = base.perturbations.preempt_on.clone();
    req.perturbations = p;
    req.timezone = spec
        .timezone
        .clone()
        .unwrap_or_else(|| DEFAULT_TIMEZONE.to_string());
    req.locale = spec
        .locale
        .clone()
        .unwrap_or_else(|| DEFAULT_LOCALE.to_string());
    // Every probe is a fresh JVM: no result cache, no warm pool (static state and the default
    // time zone / locale must not leak between probes).
    req.no_cache = true;
    req.no_warm_pool = true;
    req
}

const FRAMEWORK_PREFIXES: &[&str] = &[
    "org.junit.",
    "junit.",
    "org.hamcrest.",
    "org.assertj.",
    "org.testng.",
    "org.opentest4j.",
    "com.google.common.truth.",
    "java.",
    "jdk.",
    "sun.",
    "kotlin.",
    "dev.rewind.",
];

fn outcome_from_record(store: &RunStore, rec: &RunRecord, cost_ms: f64) -> ProbeOutcome {
    let outcome = classify_outcome(rec);
    let (failure_kind, failure_message, failure_location, location_is_framework) =
        match rec.failure.as_ref() {
            Some(f) => {
                let loc = f.location.as_ref().map(|l| {
                    let mut s = l.file.clone();
                    if let Some(line) = l.line {
                        s.push_str(&format!(":{line}"));
                    }
                    if let Some(func) = &l.function {
                        s.push_str(&format!(" ({func})"));
                    }
                    s
                });
                let fw = f.location.as_ref().is_some_and(|l| {
                    l.function
                        .as_deref()
                        .is_some_and(|func| FRAMEWORK_PREFIXES.iter().any(|p| func.starts_with(p)))
                        || l.function.is_none()
                });
                (
                    Some(f.kind.clone()),
                    Some(first_line(&f.message)).filter(|s| !s.is_empty()),
                    loc,
                    fw,
                )
            }
            None => (None, None, None, false),
        };
    let mut test_results = Vec::new();
    if let Ok((_, dir)) = store.resolve_run(&rec.run_id) {
        if let Ok((events, _)) = store.read_run_events(&dir) {
            for ev in events {
                if ev.op == "ASSERTION_ENTRY" && !ev.res.is_empty() {
                    test_results.push(TestResult {
                        test_id: ev.res.clone(),
                        failed: !ev.detail.is_empty(),
                    });
                }
            }
        }
    }
    ProbeOutcome {
        run_id: rec.run_id.clone(),
        outcome,
        event_hash: rec.event_hash.clone(),
        target: rec.target.clone(),
        failure_kind,
        failure_message,
        failure_location,
        location_is_framework,
        test_results,
        cost_ms,
    }
}

impl JvmProbeExecutor {
    fn time_budget_exceeded(&self) -> bool {
        self.time_budget_ms > 0 && self.elapsed_ms() >= self.time_budget_ms
    }

    fn remaining_budget_ms(&self) -> Option<u64> {
        if self.time_budget_ms == 0 {
            None
        } else {
            Some(self.time_budget_ms.saturating_sub(self.elapsed_ms()))
        }
    }

    fn run_one(&self, spec: &ProbeSpec, slot_idx: usize) -> ProbeOutcome {
        let target = spec.target_string();
        let Some(ctx) = self.modules.get(&spec.module) else {
            return ProbeOutcome::harness_error(
                &target,
                &format!("no execution context for module {}", spec.module),
            );
        };
        let mut req = build_probe_request(&ctx.base_req, spec);
        apply_multi_worker_port_isolation(&mut req, self.jobs, slot_idx);
        if let Some(rem) = self.remaining_budget_ms() {
            let cap = rem.max(1_000);
            if req.wall_timeout_ms == 0 || cap < req.wall_timeout_ms {
                req.wall_timeout_ms = cap;
            }
        }
        let t0 = Instant::now();
        let res = execute_single_run(&self.store, ctx.adapter.as_ref(), &req);
        let cost = t0.elapsed().as_secs_f64() * 1000.0;
        match res {
            Ok(rec) => outcome_from_record(&self.store, &rec, cost),
            Err(e) => {
                let mut o = ProbeOutcome::harness_error(&target, &format!("{e:#}"));
                o.cost_ms = cost;
                o
            }
        }
    }
}

impl ProbeExecutor for JvmProbeExecutor {
    fn run_batch(&mut self, specs: &[ProbeSpec]) -> Vec<ProbeOutcome> {
        let this: &JvmProbeExecutor = self;
        let mut out: Vec<Option<ProbeOutcome>> = vec![None; specs.len()];
        for (chunk_idx, chunk) in specs.chunks(this.jobs.max(1)).enumerate() {
            let base = chunk_idx * this.jobs.max(1);
            if this.time_budget_exceeded() {
                for (i, spec) in specs[base..].iter().enumerate() {
                    out[base + i] = Some(ProbeOutcome::harness_error(
                        &spec.target_string(),
                        "time budget exceeded",
                    ));
                }
                break;
            }
            std::thread::scope(|scope| {
                let handles: Vec<_> = chunk
                    .iter()
                    .enumerate()
                    .map(|(i, spec)| (base + i, spec, scope.spawn(move || this.run_one(spec, i))))
                    .collect();
                for (i, spec, h) in handles {
                    out[i] = Some(h.join().unwrap_or_else(|_| {
                        ProbeOutcome::harness_error(&spec.target_string(), "probe thread panicked")
                    }));
                }
            });
        }
        out.into_iter()
            .zip(specs)
            .map(|(o, s)| {
                o.unwrap_or_else(|| ProbeOutcome::harness_error(&s.target_string(), "not executed"))
            })
            .collect()
    }

    fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn parallelism(&self) -> usize {
        self.jobs.max(1)
    }
}

// ---------------------------------------------------------------------------
// Discovery of compiled test classes
// ---------------------------------------------------------------------------

struct ModuleSpec {
    key: String,
    test_roots: Vec<PathBuf>,
    project_roots: Vec<PathBuf>,
    gradle_task: Option<String>,
}

fn absolutize(base: &Path, p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    }
}

fn split_cp(cp: &str, base: &Path) -> Vec<PathBuf> {
    std::env::split_paths(cp)
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| absolutize(base, &p))
        .collect()
}

fn build_hint(suite_build: BuildSystemKind, task: &str, module_path: &str) -> String {
    match suite_build {
        BuildSystemKind::Gradle => {
            let classes_task = match task.rsplit_once(':') {
                Some((prefix, t)) => format!("{prefix}:{t}Classes"),
                None => format!("{task}Classes"),
            };
            format!("./gradlew {classes_task}")
        }
        _ => {
            if module_path == "." || module_path.is_empty() {
                "mvn -q test-compile".to_string()
            } else {
                format!("mvn -q test-compile -pl {module_path} -am")
            }
        }
    }
}

/// Minimal glob (`*`, `?`) over class names.
fn glob_match(pattern: &str, text: &str) -> bool {
    fn rec(p: &[u8], t: &[u8]) -> bool {
        match (p.first(), t.first()) {
            (None, None) => true,
            (Some(b'*'), _) => rec(&p[1..], t) || (!t.is_empty() && rec(p, &t[1..])),
            (Some(b'?'), Some(_)) => rec(&p[1..], &t[1..]),
            (Some(a), Some(b)) if a == b => rec(&p[1..], &t[1..]),
            _ => false,
        }
    }
    rec(pattern.as_bytes(), text.as_bytes())
}

fn detect_host_env() -> Option<(String, String)> {
    let tz = std::env::var("TZ")
        .ok()
        .map(|s| s.trim().trim_start_matches(':').to_string())
        .filter(|s| !s.is_empty() && !s.starts_with('/'))
        .or_else(|| {
            fs::read_link("/etc/localtime").ok().and_then(|p| {
                p.to_string_lossy()
                    .split("zoneinfo/")
                    .nth(1)
                    .map(str::to_string)
            })
        })
        .unwrap_or_else(|| "UTC".to_string());
    let raw_locale = ["LC_ALL", "LANG"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .find(|v| !v.trim().is_empty())
        .unwrap_or_default();
    let base = raw_locale
        .split(['.', '@'])
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    let locale = if base.is_empty() || base == "C" || base == "POSIX" {
        "ROOT".to_string()
    } else {
        base
    };
    if (tz == "UTC" || tz == "Etc/UTC") && locale == "ROOT" {
        None
    } else {
        Some((tz, locale))
    }
}

// ---------------------------------------------------------------------------
// Report rendering
// ---------------------------------------------------------------------------

struct ReproContext {
    cd_prefix: String,
    cp_flag: String,
    extra_flags: String,
}

impl ReproContext {
    fn check(&self, seed: Option<u64>, flags: &[String], targets: &[String], seeds: u32) -> String {
        let mut s = format!(
            "{}rewind check --runtime jvm{} --junit{}",
            self.cd_prefix, self.cp_flag, self.extra_flags
        );
        if let Some(seed) = seed {
            s.push_str(&format!(" --seed {seed}"));
        }
        s.push_str(&format!(" --seeds {seeds}"));
        for f in flags {
            s.push(' ');
            s.push_str(&shell_quote_arg(f));
        }
        s.push_str(" --");
        for t in targets {
            s.push(' ');
            s.push_str(&shell_quote_arg(t));
        }
        s
    }
}

fn flake_view(c: &FlakeCandidate, repro: &ReproContext) -> Value {
    let category = c.category.unwrap_or(FlakeCategory::Concurrency);
    json!({
        "testId": c.test_id,
        "category": category.as_str(),
        "arm": arm_name(c.arm),
        "variant": c.variant,
        "seed": c.seed,
        "failure": c.failure,
        "culprit": c.culprit_loc,
        "polluter": c.polluter,
        "witness": c.minimal_witness,
        "runIds": {
            "failTwin": c.fail_twin_run_id,
            "passTwin": c.pass_twin_run_id,
            "replay": c.replay_run_id,
        },
        "eventHash": c.fail_twin_hash,
        "repro": repro.check(c.seed, &c.repro_flags, &c.repro_targets, 1),
        "fixHint": category.fix_hint(),
    })
}

#[derive(Default)]
struct Report {
    verdict: Option<HuntVerdict>,
    inconclusive_reason: Option<String>,
    classes: Vec<TestClassInfo>,
    not_executed: Vec<(String, String)>,
    not_compiled: Vec<(String, String)>,
    planned: Vec<PlannedUnit>,
    plan_unprobed: Vec<UnprobedEntry>,
    hunt: Option<HuntResult>,
    proof: Option<UnleashProofReport>,
}

fn arm_summary(exec: &HuntExecution) -> Vec<String> {
    let mut lines = Vec::new();
    for (arm, a) in &exec.probes {
        lines.push(format!(
            "  {arm:<22} scheduled={:<4} executed={:<4} invalid={:<3} hits={:<3} cost={:.1}s",
            a.scheduled,
            a.executed,
            a.invalid,
            a.hits,
            a.cost_ms / 1000.0
        ));
    }
    lines
}

fn render_text(
    args: &UnleashArgs,
    manifest: &DiscoveryManifest,
    report: &Report,
    repro: &ReproContext,
) -> Vec<String> {
    let mut lines = Vec::new();
    let systems: Vec<String> = manifest
        .build_systems
        .iter()
        .map(|b| format!("{b:?}").to_ascii_lowercase())
        .collect();
    let n_tests: usize = report.classes.iter().map(|c| c.test_methods.len()).sum();
    lines.push(format!(
        "unleash: {}  build systems: [{}]  test classes: {} ({} tests)",
        manifest.repo_root,
        systems.join(", "),
        report.classes.len(),
        n_tests
    ));
    let admitted: &[FlakeCandidate] = report
        .proof
        .as_ref()
        .map(|p| p.admitted_flakes.as_slice())
        .unwrap_or(&[]);
    if !admitted.is_empty() {
        lines.push(String::new());
        lines.push(format!("flaky tests found ({}):", admitted.len()));
        for (i, c) in admitted.iter().enumerate() {
            let cat = c.category.unwrap_or(FlakeCategory::Concurrency);
            lines.push(format!(
                "  {}. {}  [{}]  arm={} variant={} seed={}",
                i + 1,
                c.test_id,
                cat.as_str(),
                arm_name(c.arm),
                c.variant.as_deref().unwrap_or("-"),
                c.seed.map(|s| s.to_string()).unwrap_or_else(|| "-".to_string())
            ));
            if let Some(f) = &c.failure {
                lines.push(format!("     failure: {f}"));
            }
            if let Some(l) = &c.culprit_loc {
                lines.push(format!("     at:      {l}"));
            }
            if let Some(w) = &c.minimal_witness {
                lines.push(format!("     witness: {w}"));
            }
            lines.push(format!(
                "     runs:    fail={} replay={} pass={}",
                c.fail_twin_run_id.as_deref().unwrap_or("-"),
                c.replay_run_id.as_deref().unwrap_or("-"),
                c.pass_twin_run_id.as_deref().unwrap_or("-")
            ));
            lines.push(format!(
                "     repro:   {}",
                repro.check(c.seed, &c.repro_flags, &c.repro_targets, 1)
            ));
            lines.push(format!("     fix:     {}", cat.fix_hint()));
        }
    }
    if let Some(h) = &report.hunt {
        if !h.unconfirmed.is_empty() {
            lines.push(String::new());
            lines.push(format!(
                "unconfirmed leads ({}): failed under a probe but could not be verified (not admitted):",
                h.unconfirmed.len()
            ));
            for u in &h.unconfirmed {
                lines.push(format!(
                    "  - {} [{} {}]: {} (fail run {}{})",
                    u.test_id,
                    u.arm,
                    u.variant,
                    u.reason,
                    u.fail_run_id,
                    u.other_run_id
                        .as_deref()
                        .map(|r| format!(", other run {r}"))
                        .unwrap_or_default()
                ));
            }
        }
        let ex = &h.execution;
        if !ex.baseline_failures.is_empty() {
            lines.push(String::new());
            lines.push(format!(
                "baseline failures ({}): fail with NO perturbation under rewind; fix these first (or they are not runnable under the agent). Not probed:",
                ex.baseline_failures.len()
            ));
            for b in &ex.baseline_failures {
                lines.push(format!(
                    "  - {}: {}: {} (run {}; also tried: {})",
                    b.class_name, b.outcome, b.first_line, b.run_id, b.triage
                ));
            }
        }
        for n in &ex.baseline_notes {
            lines.push(format!("note: {}: {}", n.class_name, n.note));
        }
    }
    for (suite, hint) in &report.not_compiled {
        lines.push(format!("not compiled: {suite}: run `{hint}` first"));
    }
    for (suite, why) in &report.not_executed {
        lines.push(format!("not executed: {suite}: {why}"));
    }
    if !report.planned.is_empty() {
        lines.push(String::new());
        lines.push(format!(
            "plan ({} units; nothing executed with --plan-only):",
            report.planned.len()
        ));
        let mut per_arm: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
        for u in &report.planned {
            let e = per_arm.entry(u.arm.as_str()).or_default();
            e.0 += 1;
            e.1 += u.runs;
        }
        for (arm, (units, runs)) in per_arm {
            lines.push(format!("  {arm:<22} units={units:<4} runs={runs}"));
        }
        for u in report.planned.iter().take(40) {
            lines.push(format!("  - {} {} ({}, {} runs)", u.arm, u.target, u.kind, u.runs));
        }
        let ne = report
            .plan_unprobed
            .iter()
            .filter(|u| u.reason.starts_with("not eligible"))
            .count();
        lines.push(format!(
            "  not eligible (class, arm) pairs: {ne}; surgical_schedule is never scheduled (it needs a crash trace: use `rewind inspect slice`)"
        ));
        for c in &report.classes {
            let r = &c.profile.risk;
            lines.push(format!(
                "  profile {}: threads={} async={} locks={} clocks={} hash/rng={} io={} static_w={} static_r={}{}",
                c.class_name,
                r.threads,
                r.async_tasks,
                r.locks_atomics,
                r.timers_clocks,
                r.rng_hash,
                r.io_net_db,
                r.static_writes,
                r.static_reads,
                if c.risk_unknown { " (unknown)" } else { "" }
            ));
        }
    }
    if let Some(h) = &report.hunt {
        let ex = &h.execution;
        lines.push(String::new());
        lines.push(format!(
            "budget: probes={} (budget {}) verification runs={} baseline runs={} wall={:.1}s stopped by: {}",
            ex.probe_executions,
            if args.budget == 0 {
                "auto".to_string()
            } else {
                args.budget.to_string()
            },
            ex.verification_runs,
            ex.baseline_runs,
            ex.wall_ms as f64 / 1000.0,
            ex.stopped_by
        ));
        lines.extend(arm_summary(ex));
        let budget_left = ex
            .unprobed
            .iter()
            .filter(|u| u.reason == "budget" || u.reason == "time")
            .count();
        if budget_left > 0 {
            lines.push(format!(
                "  {budget_left} eligible units left unprobed (budget/time); raise --budget/--time-budget"
            ));
        }
        lines.push(format!(
            "  baselined {}/{} classes; statically pure (schedule arms skipped): {}",
            ex.classes_baselined,
            ex.classes_discovered,
            ex.pruned_pure.len()
        ));
    }
    if let Some(p) = &report.proof {
        if !p.rejected_candidates.is_empty() {
            lines.push(format!(
                "rejected candidates: {}",
                p.rejected_candidates
                    .iter()
                    .map(|d| format!(
                        "{} ({})",
                        d.test_id,
                        d.reject_reason.as_deref().unwrap_or("gate")
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    if let Some(out) = &args.out {
        lines.push(format!("wrote report: {}", out.display()));
    }
    let verdict = report.verdict.unwrap_or(HuntVerdict::Inconclusive);
    lines.push(String::new());
    lines.push(match (&report.inconclusive_reason, verdict) {
        (Some(r), HuntVerdict::Inconclusive) => format!("verdict: inconclusive: {r}"),
        (_, HuntVerdict::FlakyTestsFound) => {
            format!("verdict: flaky_tests_found ({} admitted)", admitted.len())
        }
        (_, v) => format!("verdict: {}", v.as_str()),
    });
    lines
}

fn build_next(args: &UnleashArgs, report: &Report, repro: &ReproContext, store: &Path) -> Vec<String> {
    let mut next: Vec<String> = Vec::new();
    let mut push = |s: String| {
        if !next.contains(&s) {
            next.push(s);
        }
    };
    let store_q = shell_quote_arg(&store.to_string_lossy());
    if let (Some(p), Some(h)) = (&report.proof, &report.hunt) {
        for c in p.admitted_flakes.iter().take(5) {
            match c.category {
                Some(FlakeCategory::OrderDependentVictim) if c.polluter.is_none() => {
                    if let Some(order) = h.order_context.get(&c.test_id) {
                        let tests: Vec<String> =
                            order.iter().take(60).map(|t| shell_quote_arg(t)).collect();
                        push(format!(
                            "{}rewind bisect order --runtime jvm{} --junit{} --victim {} -- {}",
                            repro.cd_prefix,
                            repro.cp_flag,
                            repro.extra_flags,
                            shell_quote_arg(&c.test_id),
                            tests.join(" ")
                        ));
                    }
                }
                Some(FlakeCategory::Concurrency) => {
                    push(repro.check(None, &[], std::slice::from_ref(&c.test_id), 200));
                    if let Some(id) = &c.fail_twin_run_id {
                        push(format!("rewind inspect where {id} --store {store_q}"));
                    }
                }
                _ => {}
            }
        }
        for b in h.execution.baseline_failures.iter().take(3) {
            push(format!("rewind inspect why-no-repro {} --store {store_q}", b.run_id));
        }
        if p.admitted_flakes.is_empty() && h.execution.valid_probe_executions > 0 {
            push(format!(
                "rewind hunt --dir {} --seeds-per-probe {} --time-budget 60m{}",
                shell_quote_arg(&args.dir.to_string_lossy()),
                args.seeds_per_probe.max(1) * 3,
                repro.cp_flag
            ));
        }
    }
    for (_, hint) in &report.not_compiled {
        push(hint.clone());
    }
    if report.verdict == Some(HuntVerdict::PlanOnly) {
        push(format!(
            "rewind hunt --dir {}{}",
            shell_quote_arg(&args.dir.to_string_lossy()),
            repro.cp_flag
        ));
    }
    next
}

fn report_json(
    manifest: &DiscoveryManifest,
    report: &Report,
    repro: &ReproContext,
    prune_fallback: &PruneReport,
) -> Value {
    let verdict = report.verdict.unwrap_or(HuntVerdict::Inconclusive);
    let proof = report.proof.clone().unwrap_or_else(|| UnleashProofReport {
        schema_version: PROOF_REPORT_SCHEMA_VERSION.to_string(),
        admitted_flakes: Vec::new(),
        rejected_candidates: Vec::new(),
        prune_report: prune_fallback.clone(),
    });
    let flakes: Vec<Value> = proof
        .admitted_flakes
        .iter()
        .map(|c| flake_view(c, repro))
        .collect();
    let (execution, unconfirmed, arms): (Value, Vec<UnconfirmedLead>, Value) = match &report.hunt {
        Some(h) => (
            serde_json::to_value(&h.execution).unwrap_or(Value::Null),
            h.unconfirmed.clone(),
            serde_json::to_value(&h.arm_stats).unwrap_or(Value::Null),
        ),
        None => (Value::Null, Vec::new(), Value::Null),
    };
    json!({
        "schemaVersion": PROOF_REPORT_SCHEMA_VERSION,
        "verdict": verdict.as_str(),
        "inconclusiveReason": report.inconclusive_reason,
        "discovery": manifest,
        "testClasses": report.classes,
        "notCompiled": report.not_compiled.iter().map(|(s, h)| json!({"suite": s, "buildCommand": h})).collect::<Vec<_>>(),
        "notExecuted": report.not_executed.iter().map(|(s, r)| json!({"suite": s, "reason": r})).collect::<Vec<_>>(),
        "planned": report.planned,
        "execution": execution,
        "flakes": flakes,
        "unconfirmed": unconfirmed,
        "banditArms": arms,
        "proofReport": proof,
    })
}

fn emit(
    args: &UnleashArgs,
    manifest: &DiscoveryManifest,
    report: &Report,
    repro: &ReproContext,
    store: &Path,
) -> Result<i32> {
    let prune_fallback = PruneReport::default();
    let next = build_next(args, report, repro, store);
    let value = report_json(manifest, report, repro, &prune_fallback);
    if let Some(out) = &args.out {
        if let Some(parent) = out.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("failed to create {}", parent.display()))?;
            }
        }
        let payload = attach_next_json(value.clone(), next.clone());
        fs::write(out, format!("{}\n", serde_json::to_string_pretty(&payload)?))
            .with_context(|| format!("failed to write unleash report to '{}'", out.display()))?;
    }
    let stdout = std::io::stdout();
    let mut w = stdout.lock();
    if args.json {
        let payload = attach_next_json(value, next);
        write_line_ignoring_broken_pipe(
            &mut w,
            format_args!("{}", serde_json::to_string_pretty(&payload)?),
        )?;
    } else {
        for line in render_text(args, manifest, report, repro) {
            if !write_line_ignoring_broken_pipe(&mut w, format_args!("{line}"))? {
                return Ok(report.verdict.unwrap_or(HuntVerdict::Inconclusive).exit_code());
            }
        }
        print_next_pointers(&mut w, &next)?;
    }
    flush_ignoring_broken_pipe(&mut w)?;
    Ok(report.verdict.unwrap_or(HuntVerdict::Inconclusive).exit_code())
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

fn parse_arms(raw: &[String]) -> Result<Vec<ProbeArm>> {
    if raw.is_empty() {
        return Ok(UNLEASH_ARMS.to_vec());
    }
    let mut arms = Vec::new();
    for r in raw.iter().flat_map(|s| s.split(',')) {
        let r = r.trim();
        if r.is_empty() {
            continue;
        }
        let arm = parse_arm(r).with_context(|| {
            format!(
                "unknown --arms value '{r}' (expected: {})",
                UNLEASH_ARMS.iter().map(|a| arm_name(*a)).collect::<Vec<_>>().join(", ")
            )
        })?;
        if arm == ProbeArm::SurgicalSchedule {
            anyhow::bail!(
                "--arms surgical_schedule is not supported by unleash: it needs a crash trace (use `rewind inspect slice` + `rewind check --strategy surgical`)"
            );
        }
        if !arms.contains(&arm) {
            arms.push(arm);
        }
    }
    Ok(arms)
}

/// `rewind unleash` handler.
pub(crate) fn run_unleash(args: &UnleashArgs) -> Result<i32> {
    let cwd = std::env::current_dir().context("failed to read the current directory")?;
    let dir = absolutize(&cwd, &args.dir);
    let manifest = discover_project(&dir)?;
    let store_dir = absolutize(&cwd, &resolve_store_dir(args.store.as_deref()));
    let store = RunStore::new(store_dir.clone());
    let arms = parse_arms(&args.arms)?;
    let time_budget_ms = parse_duration_ns(&args.time_budget)
        .with_context(|| format!("invalid --time-budget '{}'", args.time_budget))?
        / 1_000_000;

    let same_dir = fs::canonicalize(&dir).ok() == fs::canonicalize(&cwd).ok();
    let cp_display = args.jvm.cp.as_ref().map(|cp| {
        if same_dir {
            cp.clone()
        } else {
            std::env::join_paths(split_cp(cp, &cwd))
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|_| cp.clone())
        }
    });
    let mut extra_flags = String::new();
    for a in &args.jvm.jvm_args {
        extra_flags.push_str(&format!(" {}", shell_quote_arg(&format!("--jvm-arg={a}"))));
    }
    if let Some(t) = &args.jvm.gradle_task {
        extra_flags.push_str(&format!(" --gradle-task {}", shell_quote_arg(t)));
    }
    for pkg in &args.jvm.include_packages {
        extra_flags.push_str(&format!(" --include-package {}", shell_quote_arg(pkg)));
    }
    for pkg in &args.jvm.exclude_packages {
        extra_flags.push_str(&format!(" --exclude-package {}", shell_quote_arg(pkg)));
    }
    let max_steps = args.max_steps.max(1);
    if max_steps != MAX_STEPS {
        extra_flags.push_str(&format!(" --max-steps {max_steps}"));
    }
    let repro = ReproContext {
        cd_prefix: if same_dir {
            String::new()
        } else {
            format!("cd {} && ", shell_quote_arg(&dir.to_string_lossy()))
        },
        cp_flag: cp_display
            .as_ref()
            .map(|cp| format!(" --cp {}", shell_quote_arg(cp)))
            .unwrap_or_default(),
        extra_flags,
    };
    let mut report = Report::default();

    // Offline ranking of externally produced candidates: verified against the store only.
    if let Some(path) = &args.candidates {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read candidates JSON '{}'", path.display()))?;
        let cands: Vec<FlakeCandidate> = serde_json::from_str(&raw)
            .with_context(|| format!("failed to parse candidates JSON '{}'", path.display()))?;
        let proof = build_verified_proof_report(cands, PruneReport::default(), &store);
        if proof.admitted_flakes.is_empty() {
            report.verdict = Some(HuntVerdict::Inconclusive);
            report.inconclusive_reason = Some(
                "offline --candidates ranking executes no probes and no candidate had verifiable run evidence"
                    .to_string(),
            );
        } else {
            report.verdict = Some(HuntVerdict::FlakyTestsFound);
        }
        report.proof = Some(proof);
        return emit(args, &manifest, &report, &repro, &store_dir);
    }

    // ---- Phase 0: compiled test classes per module ----
    let cp_dirs: Vec<PathBuf> = args
        .jvm
        .cp
        .as_deref()
        .map(|cp| split_cp(cp, &cwd).into_iter().filter(|p| p.is_dir()).collect())
        .unwrap_or_default();
    let mut modules: Vec<ModuleSpec> = Vec::new();
    if !args.test_classes.is_empty() {
        let roots: Vec<PathBuf> = args.test_classes.iter().map(|p| absolutize(&cwd, p)).collect();
        let mut project = roots.clone();
        project.extend(cp_dirs.iter().cloned());
        modules.push(ModuleSpec {
            key: "explicit".to_string(),
            test_roots: roots,
            project_roots: project,
            gradle_task: args.jvm.gradle_task.clone(),
        });
    } else {
        for suite in &manifest.suites {
            match suite.build_system {
                BuildSystemKind::Gradle | BuildSystemKind::Maven if suite.runtime == "jvm" => {
                    let mdir = if suite.module_path == "." || suite.module_path.is_empty() {
                        dir.clone()
                    } else {
                        dir.join(&suite.module_path)
                    };
                    let roots = conventional_test_class_roots(&mdir);
                    if roots.is_empty() {
                        report.not_compiled.push((
                            suite.id.clone(),
                            build_hint(suite.build_system, &suite.task_or_target, &suite.module_path),
                        ));
                        continue;
                    }
                    let mut project = roots.clone();
                    project.extend(conventional_main_class_roots(&mdir));
                    project.extend(cp_dirs.iter().cloned());
                    let gradle_task = args.jvm.gradle_task.clone().or_else(|| {
                        (suite.build_system == BuildSystemKind::Gradle && args.jvm.cp.is_none())
                            .then(|| suite.task_or_target.clone())
                    });
                    modules.push(ModuleSpec {
                        key: suite.id.clone(),
                        test_roots: roots,
                        project_roots: project,
                        gradle_task,
                    });
                }
                BuildSystemKind::Bazel => report.not_executed.push((
                    suite.id.clone(),
                    "bazel targets are not executed by unleash; pass --cp and --test-classes for the compiled classes".to_string(),
                )),
                _ if suite.runtime == "python" => report.not_executed.push((
                    suite.id.clone(),
                    "python unleash execution is not implemented".to_string(),
                )),
                _ => report.not_executed.push((
                    suite.id.clone(),
                    format!("unsupported suite runtime '{}'", suite.runtime),
                )),
            }
        }
    }

    // ---- Phase 1: enumerate + profile ----
    let profile_overrides: BTreeMap<String, TestRiskProfile> = match &args.profiles {
        Some(p) => {
            let raw = fs::read_to_string(p)
                .with_context(|| format!("failed to read profiles JSON '{}'", p.display()))?;
            let v: Vec<TestRiskProfile> = serde_json::from_str(&raw)
                .with_context(|| format!("failed to parse profiles JSON '{}'", p.display()))?;
            v.into_iter().map(|p| (p.test_id.clone(), p)).collect()
        }
        None => BTreeMap::new(),
    };
    let mut classes: Vec<TestClassInfo> = Vec::new();
    for m in &modules {
        let index = ClassIndex::from_dirs(&m.project_roots)?;
        let table = ClassFactsTable::build(&index);
        let names = class_names_under(&m.test_roots)?;
        for mut c in enumerate_test_classes(&table, &names, &m.key) {
            if !args.include.is_empty() && !args.include.iter().any(|g| glob_match(g, &c.class_name)) {
                continue;
            }
            if args.exclude.iter().any(|g| glob_match(g, &c.class_name)) {
                continue;
            }
            if let Some(o) = profile_overrides.get(&c.class_name) {
                c.profile = o.clone();
                c.risk_unknown = false;
            }
            classes.push(c);
        }
    }
    report.classes = classes.clone();
    if classes.is_empty() {
        report.verdict = Some(HuntVerdict::Inconclusive);
        report.inconclusive_reason = Some(if !report.not_compiled.is_empty() && modules.is_empty() {
            format!(
                "no compiled test classes found; build them first: {}",
                report
                    .not_compiled
                    .iter()
                    .map(|(_, h)| format!("`{h}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        } else if modules.is_empty() {
            "no executable JVM test suite found (pass --cp and --test-classes for compiled classes)".to_string()
        } else {
            "compiled classes were found but none is a runnable test class (after --include/--exclude)".to_string()
        });
        return emit(args, &manifest, &report, &repro, &store_dir);
    }

    let cfg = HuntConfig {
        seed: args.seed,
        budget: args.budget,
        time_budget_ms,
        seeds_per_probe: args.seeds_per_probe.max(1),
        arms,
        host_env: detect_host_env(),
        ..HuntConfig::default()
    };

    if args.plan_only {
        let (planned, unprobed) = plan_units(&classes, &cfg);
        report.planned = planned;
        report.plan_unprobed = unprobed;
        report.verdict = Some(HuntVerdict::PlanOnly);
        return emit(args, &manifest, &report, &repro, &store_dir);
    }

    // ---- Phase 2: resolve one JVM execution context per module ----
    let phase2_start = Instant::now();
    let cwd_guard = CwdGuard::enter(&dir)?;
    let cp_abs = args.jvm.cp.as_ref().map(|cp| {
        std::env::join_paths(split_cp(cp, &cwd))
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|_| cp.clone())
    });
    let mut contexts = BTreeMap::new();
    for m in &modules {
        if time_budget_ms > 0
            && u64::try_from(phase2_start.elapsed().as_millis()).unwrap_or(u64::MAX) >= time_budget_ms
        {
            report.not_executed.push((
                m.key.clone(),
                "time budget exceeded before classpath resolution".to_string(),
            ));
            break;
        }
        let Some(first) = classes.iter().find(|c| c.module == m.key) else {
            continue;
        };
        let mut jvm: JvmCliExtra = args.jvm.clone();
        jvm.junit = true;
        jvm.cp = cp_abs.clone();
        jvm.gradle_task = m.gradle_task.clone();
        let check_args = build_check_args(
            vec![first.class_name.clone()],
            Some(store_dir.clone()),
            args.seed,
            CliStrategy::Pct,
            max_steps,
            TIMEOUT_VIRTUAL.to_string(),
        );
        let timeout_ns = parse_duration_ns(TIMEOUT_VIRTUAL)?;
        match (JvmBackend { extra: jvm }).resolve_for_check(&check_args, timeout_ns) {
            Ok(ctx) => {
                let (adapter, mut req) = build_run_request_from_ctx(
                    ctx,
                    StrategyKind::Pct,
                    args.seed,
                    max_steps,
                    timeout_ns,
                    true,
                );
                req.port_isolation = args.jobs.max(1) > 1;
                contexts.insert(
                    m.key.clone(),
                    ModuleContext {
                        adapter,
                        base_req: req,
                    },
                );
            }
            Err(e) => report.not_executed.push((
                m.key.clone(),
                format!("JVM classpath/launch resolution failed: {e:#}"),
            )),
        }
    }
    let runnable: Vec<TestClassInfo> = classes
        .into_iter()
        .filter(|c| contexts.contains_key(&c.module))
        .collect();
    if runnable.is_empty() {
        drop(cwd_guard);
        report.verdict = Some(HuntVerdict::Inconclusive);
        report.inconclusive_reason =
            Some("no module's JVM classpath could be resolved (pass --cp)".to_string());
        return emit(args, &manifest, &report, &repro, &store_dir);
    }
    store.ensure_root()?;
    let mut exec = JvmProbeExecutor {
        store: store.clone(),
        modules: contexts,
        jobs: args.jobs.max(1),
        start: phase2_start,
        time_budget_ms,
    };
    let result = run_hunt(&runnable, &cfg, &mut exec);
    let proof = build_verified_proof_report(
        result.candidates.clone(),
        result.prune_report.clone(),
        &store,
    );
    let unresolved_failures =
        count_unresolved_failures(&result.unconfirmed) + proof.rejected_candidates.len();
    let (verdict, reason) = hunt_verdict_with_unresolved(
        result.execution.valid_probe_executions,
        proof.admitted_flakes.len(),
        unresolved_failures,
    );
    report.verdict = Some(verdict);
    report.inconclusive_reason = reason.map(|r| {
        if result.execution.classes_baselined == 0 {
            format!("{r}: every test class failed its unperturbed baseline")
        } else {
            r
        }
    });
    report.classes = runnable;
    report.hunt = Some(result);
    report.proof = Some(proof);
    drop(cwd_guard);
    emit(args, &manifest, &report, &repro, &store_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rewind_core::unleash::hunt::ReplayDisposition;

    #[test]
    fn unleash_glob_and_arm_parsing() {
        assert!(glob_match("seed.tests.*", "seed.tests.RaceTest"));
        assert!(glob_match("*Race*", "seed.tests.RaceTest"));
        assert!(!glob_match("*Clean*", "seed.tests.RaceTest"));
        assert!(glob_match("a.?Test", "a.BTest"));
        assert_eq!(
            parse_arms(&["nondex_shuffle,tuscan-order".to_string()]).unwrap(),
            vec![ProbeArm::NonDexShuffle, ProbeArm::TuscanOrder]
        );
        assert!(parse_arms(&["surgical_schedule".to_string()]).is_err());
        assert!(parse_arms(&["nope".to_string()]).is_err());
        assert_eq!(parse_arms(&[]).unwrap(), UNLEASH_ARMS.to_vec());
    }

    #[test]
    fn unleash_build_hints_and_repro_command() {
        assert_eq!(
            build_hint(BuildSystemKind::Gradle, ":sub:test", "sub"),
            "./gradlew :sub:testClasses"
        );
        assert_eq!(build_hint(BuildSystemKind::Gradle, "test", "."), "./gradlew testClasses");
        assert_eq!(build_hint(BuildSystemKind::Maven, "-pl svc test", "svc"), "mvn -q test-compile -pl svc -am");
        let repro = ReproContext {
            cd_prefix: String::new(),
            cp_flag: " --cp 'a:b c'".to_string(),
            extra_flags: String::new(),
        };
        let spec = ProbeSpec {
            module: "m".to_string(),
            targets: vec!["p.T#x".to_string()],
            seed: 3,
            timezone: Some("Asia/Kolkata".to_string()),
            locale: Some("tr_TR".to_string()),
            ..ProbeSpec::default()
        };
        assert_eq!(
            repro.check(Some(3), &spec.repro_flags(), &spec.targets, 1),
            "rewind check --runtime jvm --cp 'a:b c' --junit --seed 3 --seeds 1 '--jvm-arg=-Duser.timezone=Asia/Kolkata' '--jvm-arg=-Duser.language=tr' '--jvm-arg=-Duser.country=TR' -- p.T#x"
        );
    }

    #[test]
    fn unleash_probe_request_applies_spec_without_cache_or_warm_pool() {
        let base = RunRequest {
            runtime: rewind_core::schema::RuntimeKind::Jvm,
            target: "x".to_string(),
            mode: rewind_core::runner::RunMode::Check,
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: 1,
            timeout_virtual_ns: 1,
            debug: false,
            inputs_hash: String::new(),
            runtime_version: String::new(),
            unmanaged_block_ms: 0,
            target_kind: "junit".to_string(),
            preempt_on: "line".to_string(),
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".to_string(),
            virtual_cpus: 4,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
            perturbations: Default::default(),
            pct_horizon: None,
            conflict_sites: Vec::new(),
            first_concurrent_step: None,
            last_concurrent_step: None,
            pass_fast: false,
            no_cache: false,
            wall_timeout_ms: 0,
            forced_step: None,
            forced_tid: None,
            record_branch_points: false,
            port_isolation: false,
            port_range_base: None,
            port_range_size: None,
            netns: false,
            snapshot: Default::default(),
            no_warm_pool: false,
        };
        let mut spec = ProbeSpec {
            module: "m".to_string(),
            targets: vec!["a.B".to_string(), "a.B".to_string()],
            seed: 9,
            strategy: Some(StrategyKind::Conflict),
            timezone: Some("Asia/Kolkata".to_string()),
            ..ProbeSpec::default()
        };
        spec.perturbations.collection_shuffle = true;
        let req = build_probe_request(&base, &spec);
        assert_eq!(req.target, "a.B a.B");
        assert_eq!(req.seed, 9);
        assert_eq!(req.strategy, StrategyKind::Conflict);
        assert!(req.perturbations.collection_shuffle);
        assert_eq!(req.timezone, "Asia/Kolkata");
        assert_eq!(req.locale, DEFAULT_LOCALE);
        assert!(req.no_cache && req.no_warm_pool);
    }

    #[test]
    fn unleash_cli_parses_include_exclude_package_and_max_steps() {
        use clap::Parser;

        #[derive(clap::Parser)]
        struct Wrap {
            #[command(flatten)]
            args: UnleashArgs,
        }

        let parsed = Wrap::try_parse_from([
            "unleash",
            "--include-package",
            "org.apache.kafka",
            "--include-package",
            "io.netty",
            "--exclude-package",
            "org.slf4j",
            "--max-steps",
            "250000",
        ])
        .expect("parse UnleashArgs");

        assert_eq!(
            parsed.args.jvm.include_packages,
            vec!["org.apache.kafka".to_string(), "io.netty".to_string()]
        );
        assert_eq!(
            parsed.args.jvm.exclude_packages,
            vec!["org.slf4j".to_string()]
        );
        assert_eq!(parsed.args.max_steps, 250_000);
    }

    #[test]
    fn unleash_cwd_guard_restores_directory_on_drop_and_early_return() {
        use std::sync::Mutex;
        use tempfile::tempdir;

        static CWD_LOCK: Mutex<()> = Mutex::new(());
        let _lock = CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let orig = fs::canonicalize(std::env::current_dir().unwrap()).unwrap();
        let tmp = tempdir().unwrap();
        let target = fs::canonicalize(tmp.path()).unwrap();

        {
            let _guard = CwdGuard::enter(&target).unwrap();
            assert_eq!(
                fs::canonicalize(std::env::current_dir().unwrap()).unwrap(),
                target
            );
        }
        assert_eq!(
            fs::canonicalize(std::env::current_dir().unwrap()).unwrap(),
            orig
        );

        let early_err = (|| -> Result<()> {
            let _guard = CwdGuard::enter(&target)?;
            anyhow::bail!("early failure")
        })();
        assert!(early_err.is_err());
        assert_eq!(
            fs::canonicalize(std::env::current_dir().unwrap()).unwrap(),
            orig
        );
    }

    #[test]
    fn unleash_multi_worker_port_isolation_assigns_disjoint_ranges_for_jobs_gt_1() {
        let base_req = RunRequest {
            runtime: rewind_core::schema::RuntimeKind::Jvm,
            target: "x".to_string(),
            mode: rewind_core::runner::RunMode::Check,
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: 1,
            timeout_virtual_ns: 1,
            debug: false,
            inputs_hash: String::new(),
            runtime_version: String::new(),
            unmanaged_block_ms: 0,
            target_kind: "junit".to_string(),
            preempt_on: "line".to_string(),
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".to_string(),
            virtual_cpus: 4,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
            perturbations: Default::default(),
            pct_horizon: None,
            conflict_sites: Vec::new(),
            first_concurrent_step: None,
            last_concurrent_step: None,
            pass_fast: false,
            no_cache: true,
            wall_timeout_ms: 0,
            forced_step: None,
            forced_tid: None,
            record_branch_points: false,
            port_isolation: false,
            port_range_base: None,
            port_range_size: None,
            netns: false,
            snapshot: Default::default(),
            no_warm_pool: true,
        };

        let mut single = base_req.clone();
        apply_multi_worker_port_isolation(&mut single, 1, 0);
        assert!(!single.port_isolation);
        assert_eq!(single.port_range_base, None);
        assert_eq!(single.port_range_size, None);

        let mut ranges: Vec<(u16, u16)> = Vec::new();
        for slot in 0..4 {
            let mut req = base_req.clone();
            apply_multi_worker_port_isolation(&mut req, 4, slot);
            assert!(req.port_isolation);
            let base = req.port_range_base.expect("port_range_base");
            let size = req.port_range_size.expect("port_range_size");
            assert_eq!(size, 64);
            // Reserve both primary [base, base + 64) and retry [base + 64, base + 128).
            ranges.push((base, base + size * 2));
        }
        for i in 0..ranges.len() {
            for j in (i + 1)..ranges.len() {
                let (a_start, a_end) = ranges[i];
                let (b_start, b_end) = ranges[j];
                assert!(
                    a_end <= b_start || b_end <= a_start,
                    "overlapping port windows: {:?} vs {:?}",
                    ranges[i],
                    ranges[j]
                );
            }
        }
    }

    #[test]
    fn unleash_run_batch_enforces_time_budget_during_phase2_baselines() {
        use rewind_core::schema::OutcomeClass;
        use std::time::Duration;
        use tempfile::tempdir;

        let tmp = tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let mut exec = JvmProbeExecutor {
            store,
            modules: BTreeMap::new(),
            jobs: 2,
            start: Instant::now() - Duration::from_millis(50),
            time_budget_ms: 10,
        };
        let specs: Vec<ProbeSpec> = (0..3)
            .map(|i| ProbeSpec {
                module: "m".to_string(),
                targets: vec![format!("p.Test{i}")],
                seed: i as u64,
                ..ProbeSpec::default()
            })
            .collect();

        let outcomes = exec.run_batch(&specs);
        assert_eq!(outcomes.len(), 3);
        for outcome in outcomes {
            assert_eq!(outcome.outcome, OutcomeClass::HarnessError);
            assert_eq!(
                outcome.failure_message.as_deref(),
                Some("time budget exceeded")
            );
        }
    }

    #[test]
    fn uh02_unresolved_deadline_leads_yield_inconclusive_verdict() {
        let deadline_lead = UnconfirmedLead {
            test_id: "p.Timed#t".to_string(),
            arm: "nondex_shuffle".to_string(),
            variant: "collection_shuffle seed=7".to_string(),
            reason: "time budget exhausted before verification".to_string(),
            fail_run_id: "run0002".to_string(),
            other_run_id: None,
            failure: Some("AssertionError".to_string()),
            replay_disposition: None,
        };
        let non_repro_lead = UnconfirmedLead {
            test_id: "p.NonRepro#t".to_string(),
            arm: "nondex_shuffle".to_string(),
            variant: "collection_shuffle seed=8".to_string(),
            reason: "not reproducible: the identical request target_pass on replay".to_string(),
            fail_run_id: "run0003".to_string(),
            other_run_id: Some("run0004".to_string()),
            failure: Some("AssertionError".to_string()),
            replay_disposition: Some(ReplayDisposition::NotReproduced),
        };
        let invalid_replay_lead = UnconfirmedLead {
            test_id: "p.InvalidReplay#t".to_string(),
            arm: "nondex_shuffle".to_string(),
            variant: "collection_shuffle seed=9".to_string(),
            reason: "replay invalid: the identical request ended with harness_error on replay"
                .to_string(),
            fail_run_id: "run0005".to_string(),
            other_run_id: None,
            failure: Some("AssertionError".to_string()),
            replay_disposition: Some(ReplayDisposition::Invalid("harness_error".to_string())),
        };

        assert_eq!(count_unresolved_failures(&[non_repro_lead.clone()]), 0);
        let (clean_verdict, clean_reason) =
            hunt_verdict_with_unresolved(5, 0, count_unresolved_failures(&[non_repro_lead]));
        assert_eq!(clean_verdict, HuntVerdict::NoFlakesFoundWithinBudget);
        assert_eq!(clean_verdict.exit_code(), 0);
        assert!(clean_reason.is_none());

        let unresolved = count_unresolved_failures(&[deadline_lead]);
        assert_eq!(unresolved, 1);
        let (verdict, reason) = hunt_verdict_with_unresolved(5, 0, unresolved);
        assert_eq!(verdict, HuntVerdict::Inconclusive);
        assert_eq!(verdict.exit_code(), 2);
        assert!(reason.as_deref().is_some_and(|r| r.contains("unresolved")));

        let invalid_unresolved = count_unresolved_failures(&[invalid_replay_lead]);
        assert_eq!(invalid_unresolved, 1);
        let (inv_verdict, inv_reason) = hunt_verdict_with_unresolved(5, 0, invalid_unresolved);
        assert_eq!(inv_verdict, HuntVerdict::Inconclusive);
        assert_eq!(inv_verdict.exit_code(), 2);
        assert!(inv_reason.as_deref().is_some_and(|r| r.contains("unresolved")));
    }
}
