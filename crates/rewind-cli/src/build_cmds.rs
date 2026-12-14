//! Build root-cause, classpath audit, hermeticity, and git-bisect CLI handlers.
#![allow(dead_code)]

use crate::pointers::{attach_next_json, print_next_pointers, shell_quote_arg};
use anyhow::Result;
use clap::{Args, ValueEnum};
use rewind_cli_common::cli::SnapshotCliArgs;
use rewind_cli_common::commands::{flush_ignoring_broken_pipe, write_line_ignoring_broken_pipe};
use rewind_core::artifact_diff::{remediation_for_category, DiffCategory};
use rewind_core::bisect_tasks::{run_bisect_tasks, BisectTasksConfig, BisectTasksReport};
use rewind_core::build_snapshot::{
    audit_build_syscalls, AuditBuildSyscallsConfig, AuditBuildSyscallsReport, BuildSyscallFinding,
};
use rewind_core::classpath_audit::{
    artifact_coordinates, audit_classpath_with_options, resolve_project_classpath,
    ClasspathAuditReport, ClasspathAuditVerdict, ClasspathSource, ClasspathSourceKind,
    EntryProblemKind, DUPLICATE_PAIR_SAMPLE_LIMIT,
};
use rewind_core::git_bisect::{
    bisect_change, check_history, BisectChangeConfig, BisectChangeReport, CheckHistoryConfig,
    CheckHistoryReport,
};
use rewind_core::input_fuzz::{
    fuzz_task_inputs, verify_normalizers, FuzzInputsConfig, FuzzInputsReport,
    NormalizerMutationKind, VerifyNormalizersConfig, VerifyNormalizersReport,
};
use rewind_core::verify_cache::{
    audit_relocatability, relativize_output_paths, verify_build_cache, AuditRelocatabilityConfig,
    AuditRelocatabilityReport, CacheRelocationVerdict, OutputArtifactDiff, VerifyCacheConfig,
    VerifyCacheReport,
};
use rewind_core::verify_inputs::{
    diff_build_inputs, suggest_task_annotations, verify_task_inputs, DiffBuildInputsReport,
    SandboxMode, SuggestAnnotationsReport, VerifyInputsConfig, VerifyInputsReport,
};
use rewind_core::why_failed::{
    analyze_why_failed_with_options, debug_variant_to_snake_case,
    FailureCause, WhyFailedBytecodeReport, WhyFailedOptions, WhyFailedReport,
};
use serde::Serialize;
use std::io::Write;
use std::path::{Path, PathBuf};

struct Out<'a, W: Write> {
    w: &'a mut W,
    keep: bool,
}

impl<'a, W: Write> Out<'a, W> {
    fn new(w: &'a mut W) -> Self {
        Self { w, keep: true }
    }

    fn line(&mut self, args: std::fmt::Arguments<'_>) -> Result<()> {
        if self.keep {
            self.keep = write_line_ignoring_broken_pipe(self.w, args)?;
        }
        Ok(())
    }

    fn finish(self, next: &[String]) -> Result<()> {
        if self.keep {
            print_next_pointers(self.w, next)?;
        }
        flush_ignoring_broken_pipe(self.w)
    }
}

fn write_json_report<T: Serialize>(
    report: &T,
    next: &[String],
    out: &mut impl Write,
) -> Result<()> {
    let val = attach_next_json(serde_json::to_value(report)?, next.to_vec());
    write_line_ignoring_broken_pipe(
        out,
        format_args!("{}", serde_json::to_string_pretty(&val)?),
    )?;
    flush_ignoring_broken_pipe(out)
}

fn diff_category_label(cat: DiffCategory) -> &'static str {
    match cat {
        DiffCategory::EntryOrder => "entry_order",
        DiffCategory::Timestamp => "timestamp",
        DiffCategory::Permissions => "permissions",
        DiffCategory::EmbeddedAbsolutePath => "embedded_absolute_path",
        DiffCategory::EmbeddedHostnameOrUser => "embedded_hostname_or_user",
        DiffCategory::ReorderedLines => "reordered_lines",
        DiffCategory::LambdaNumbering => "lambda_numbering",
        DiffCategory::ContentDiff => "content_diff",
    }
}

fn format_categories(cats: &[DiffCategory]) -> String {
    cats.iter()
        .map(|c| diff_category_label(*c))
        .collect::<Vec<_>>()
        .join(", ")
}

fn default_tasks(tasks: &[String]) -> Vec<String> {
    let filtered: Vec<String> = tasks
        .iter()
        .filter(|t| t.as_str() != "--")
        .cloned()
        .collect();
    if filtered.is_empty() {
        vec!["build".to_string()]
    } else {
        filtered
    }
}

fn write_output_artifact_diffs<W: Write>(
    out: &mut Out<'_, W>,
    diffs: &[OutputArtifactDiff],
) -> Result<()> {
    for d in diffs {
        let cats = if d.categories.is_empty() {
            String::new()
        } else {
            format!(" categories=[{}]", format_categories(&d.categories))
        };
        out.line(format_args!(
            "  diff [{}]: {} identical={}{} - {}",
            d.status, d.relative_path, d.identical, cats, d.summary
        ))?;
    }
    Ok(())
}

fn write_categories_and_remediations<W: Write>(
    out: &mut Out<'_, W>,
    categories: &[DiffCategory],
    remediations: &[String],
) -> Result<()> {
    if !categories.is_empty() {
        out.line(format_args!(
            "categories: {}",
            format_categories(categories)
        ))?;
    }
    if !remediations.is_empty() {
        for rem in remediations {
            out.line(format_args!("  remediation: {rem}"))?;
        }
    } else {
        for &cat in categories {
            out.line(format_args!(
                "  remediation [{}]: {}",
                diff_category_label(cat),
                remediation_for_category(cat)
            ))?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 1. why-failed
// ---------------------------------------------------------------------------

/// CLI arguments for `rewind why-failed`.
#[derive(Clone, Debug, Args)]
pub struct WhyFailedArgs {
    /// Gradle project directory to inspect.
    #[arg(long, default_value = ".", value_name = "PATH")]
    pub dir: PathBuf,

    /// Optional Gradle build log file to correlate with reports.
    #[arg(long, value_name = "PATH")]
    pub log: Option<PathBuf>,

    /// Also run the static bytecode lint (concurrency detectors and Gradle static checks) over
    /// the project's compiled classes (`build/classes/**`). Findings are listed in their own
    /// section (`concurrencyFindings` / `gradleStaticFindings` in JSON); they are not linked to
    /// the failure and never change `status`. Off by default because it can be slow on large
    /// projects; `rewind audit-bytecode` runs the same lint standalone.
    #[arg(long)]
    pub bytecode_lint: bool,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,
}

fn mentions_state_leak_or_order_signal(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "state leak",
        "state_leak",
        "state-leak",
        "static mutation",
        "static_mutation",
        "static-mutation",
        "order-dependent",
        "order dependent",
        "order_dependent",
        "test pollution",
    ]
    .iter()
    .any(|pat| lower.contains(pat))
}

/// Path of the Layer 0 diagnose init script as `rewind install-gradle` lays it out, and whether
/// it is already installed.
fn diagnose_init_script_path() -> (String, bool) {
    let home = std::env::var_os("REWIND_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".rewind")));
    match home {
        Some(h) => {
            let p = h.join("gradle/rewind-diagnose-init.gradle.kts");
            let exists = p.is_file();
            (p.to_string_lossy().into_owned(), exists)
        }
        None => ("~/.rewind/gradle/rewind-diagnose-init.gradle.kts".to_string(), false),
    }
}

/// Commands that capture a failing build with the diagnose init script and analyse it.
fn why_failed_capture_pointers(dir_q: &str, tasks: &[String]) -> Vec<String> {
    let (init, installed) = diagnose_init_script_path();
    let mut next = Vec::new();
    if !installed {
        next.push("rewind install-gradle".to_string());
    }
    let task_args = if tasks.is_empty() {
        "build".to_string()
    } else {
        tasks.iter().map(|t| shell_quote_arg(t)).collect::<Vec<_>>().join(" ")
    };
    next.push(format!(
        "cd {dir_q} && ./gradlew -I {} {task_args} 2>&1 | tee build.log",
        shell_quote_arg(&init)
    ));
    next.push(format!("rewind why-failed --dir {dir_q} --log {dir_q}/build.log"));
    next
}

fn build_why_failed_next_pointers(
    report: &WhyFailedReport,
    failure_causes: &[FailureCause],
    log: Option<&Path>,
) -> Vec<String> {
    let dir_q = shell_quote_arg(&report.project_dir);
    if report.status == "no_failures_found" {
        return why_failed_capture_pointers(&dir_q, &[]);
    }
    let mut next: Vec<String> = Vec::new();
    let push = |next: &mut Vec<String>, cmd: String| {
        if !next.contains(&cmd) {
            next.push(cmd);
        }
    };
    // Root cause first: commands that act on the concrete cause of each failure.
    for c in failure_causes {
        let task = c.task_path.as_deref();
        match (c.kind.as_str(), task) {
            // Fix the first compiler error, then re-run the task (shuffled builds cannot help).
            ("compilation", Some(t)) => push(
                &mut next,
                format!("cd {dir_q} && ./gradlew {}", shell_quote_arg(t)),
            ),
            ("dependency_not_found", Some(t)) => {
                let coordinate = c
                    .root_cause
                    .as_deref()
                    .and_then(|r| r.split_once("Could not find "))
                    .map(|(_, rest)| rest.trim().trim_end_matches('.'))
                    .filter(|rest| !rest.is_empty());
                if let Some(coord) = coordinate {
                    let ga: String = coord.split(':').take(2).collect::<Vec<_>>().join(":");
                    // :compileTestJava -> testCompileClasspath, :app:compileJava -> compileClasspath
                    let (proj, leaf) = t.rsplit_once(':').unwrap_or(("", t));
                    let source_set = leaf
                        .strip_prefix("compile")
                        .and_then(|s| s.strip_suffix("Java").or_else(|| s.strip_suffix("Kotlin")))
                        .unwrap_or("");
                    let configuration = if source_set.is_empty() {
                        "compileClasspath".to_string()
                    } else {
                        let mut ch = source_set.chars();
                        let first = ch.next().map(|f| f.to_ascii_lowercase()).unwrap_or_default();
                        format!("{first}{}CompileClasspath", ch.as_str())
                    };
                    let proj = if proj.is_empty() { String::new() } else { format!("{proj}:") };
                    push(
                        &mut next,
                        format!(
                            "cd {dir_q} && ./gradlew {proj}dependencyInsight --configuration {configuration} --dependency {}",
                            shell_quote_arg(&ga)
                        ),
                    );
                }
            }
            // A dead worker: its last output, not a re-run of shuffled builds.
            ("worker_crash" | "test_worker_crash", Some(t)) => push(
                &mut next,
                format!("cd {dir_q} && ./gradlew {} --info", shell_quote_arg(t)),
            ),
            // Configuration-time failure: the full stack of the build-script error.
            (_, None) => push(&mut next, format!("cd {dir_q} && ./gradlew help --stacktrace")),
            _ => {}
        }
    }
    for mp in &report.missing_producers {
        if let Some(ref producer) = mp.producer_task {
            push(
                &mut next,
                format!(
                    "rewind check-build --dir {dir_q} --seeds 10 -- {} {}",
                    shell_quote_arg(producer),
                    shell_quote_arg(&mp.consumer_task)
                ),
            );
        } else if mp.missing_kind == "class" || mp.missing_kind == "symbol" {
            push(
                &mut next,
                format!(
                    "rewind audit-classpath --dir {dir_q} --symbol {}",
                    shell_quote_arg(&mp.missing_resource)
                ),
            );
        } else if mp.missing_kind == "file" && !mp.ambiguous {
            // No recorded output names the producer (Layer 0 records neither the outputs of
            // tasks that did not run nor undeclared file reads): find the writer in the scripts.
            let base = mp
                .missing_resource
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(&mp.missing_resource);
            if !base.is_empty() {
                push(
                    &mut next,
                    format!(
                        "cd {dir_q} && grep -rn --include='*.gradle' --include='*.gradle.kts' --include='*.kt' --include='*.java' -e {} .",
                        shell_quote_arg(base)
                    ),
                );
            }
        }
    }
    for sig in report.signatures.iter().filter(|s| s.id == "classpath_abi_linkage") {
        push(
            &mut next,
            format!(
                "rewind audit-classpath --dir {dir_q} --error {}",
                shell_quote_arg(sig.matched_text.trim())
            ),
        );
    }
    if let Some(first) = report.first_changed_task.as_deref() {
        if !report.failed_tasks.is_empty() && !report.failed_tasks.iter().any(|t| t == first) {
            let mut tasks = vec![shell_quote_arg(first)];
            tasks.extend(report.failed_tasks.iter().map(|t| shell_quote_arg(t)));
            push(
                &mut next,
                format!("rewind bisect-tasks --dir {dir_q} --seeds 10 -- {}", tasks.join(" ")),
            );
        }
    }
    let has_hermeticity_evidence = report
        .reports_read
        .iter()
        .any(|r| r == "hermeticity-report.json" || r == "cache-fingerprints.json")
        && report.upstream_causal_chain.iter().any(|s| {
            s.change_reasons.iter().any(|r| {
                let lower = r.to_ascii_lowercase();
                lower.contains("undeclared") || lower.contains("overlap")
            })
        });
    if has_hermeticity_evidence {
        push(&mut next, format!("rewind suggest-task-annotations --dir {dir_q}"));
    }
    let has_order_leak = report
        .signatures
        .iter()
        .any(|s| s.id == "order_dependent_state_leak")
        || mentions_state_leak_or_order_signal(&report.summary)
        || report
            .failed_tasks
            .iter()
            .any(|t| mentions_state_leak_or_order_signal(t));
    if has_order_leak && !next.iter().any(|c| c == "rewind bisect-order") {
        next.push("rewind bisect-order".to_string());
    }
    for sig in &report.signatures {
        for cmd in &sig.next_commands {
            if !next.contains(cmd) {
                next.push(cmd.clone());
            }
        }
    }
    if next.is_empty() && log.is_none() {
        // Nothing actionable from the reports alone: the console log usually holds the cause.
        next.extend(why_failed_capture_pointers(&dir_q, &report.failed_tasks));
    }
    next
}

fn write_why_failed_output(
    full: &WhyFailedBytecodeReport,
    next: &[String],
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    let report = &full.report;
    if json_mode {
        let mut val = serde_json::to_value(report)?;
        if let Some(obj) = val.as_object_mut() {
            if !full.failure_causes.is_empty() {
                obj.insert("failureCauses".into(), serde_json::to_value(&full.failure_causes)?);
            }
            if !full.crash_slices.is_empty() {
                obj.insert("crashSlices".into(), serde_json::to_value(&full.crash_slices)?);
            }
            if full.bytecode_lint_ran {
                obj.insert(
                    "concurrencyFindings".into(),
                    serde_json::to_value(&full.concurrency_findings)?,
                );
                obj.insert(
                    "gradleStaticFindings".into(),
                    serde_json::to_value(&full.gradle_static_findings)?,
                );
            }
            if !full.bytecode_errors.is_empty() {
                obj.insert("bytecodeErrors".into(), serde_json::to_value(&full.bytecode_errors)?);
            }
        }
        return write_json_report(&val, next, out);
    }
    let mut o = Out::new(out);
    o.line(format_args!(
        "why-failed: status={} project={}",
        report.status, report.project_dir
    ))?;
    if report.status == "no_failures_found" {
        o.line(format_args!(
            "no failure evidence: no failed task, failed test, failed failure-report.json or failure signature was found"
        ))?;
    }
    if !report.reports_read.is_empty() {
        o.line(format_args!("reports: {}", report.reports_read.join(", ")))?;
    }
    if !report.failed_tasks.is_empty() {
        o.line(format_args!(
            "failed tasks: {}",
            report.failed_tasks.join(", ")
        ))?;
    }
    for c in &full.failure_causes {
        let label = c.task_path.as_deref().unwrap_or("<configuration>");
        let cause = c.root_cause.as_deref().unwrap_or("(no concrete cause recorded)");
        o.line(format_args!("root cause [{label}] ({}): {cause}", c.kind))?;
        if let Some(ref w) = c.where_location {
            o.line(format_args!("  where: {} {}", w.kind, w.display()))?;
        }
        for ce in &c.compiler_errors {
            o.line(format_args!("  compiler error: {}", ce.display()))?;
        }
    }
    if let Some(ref first) = report.first_changed_task {
        o.line(format_args!("first changed task: {first}"))?;
    }
    for step in &report.upstream_causal_chain {
        let tag = if step.failed {
            "FAILED"
        } else if step.is_first_changed {
            "FIRST-CHANGED"
        } else if step.changed {
            "CHANGED"
        } else {
            "OK"
        };
        o.line(format_args!(
            "  #{}: {} [{}] outcome={}",
            step.order_index, step.task_path, tag, step.outcome
        ))?;
        for r in &step.change_reasons {
            o.line(format_args!("    change: {r}"))?;
        }
        for r in &step.execution_reasons {
            o.line(format_args!("    exec: {r}"))?;
        }
    }
    for mp in &report.missing_producers {
        o.line(format_args!(
            "  missing-producer: consumer={} resource={} kind={} producer={}",
            mp.consumer_task,
            mp.missing_resource,
            mp.missing_kind,
            mp.producer_task.as_deref().unwrap_or("<unknown>")
        ))?;
        o.line(format_args!("    evidence: {}", mp.evidence))?;
        if mp.ambiguous {
            o.line(format_args!(
                "    ambiguous producer candidates: {}",
                mp.producer_candidates.join(", ")
            ))?;
        }
        if let Some(ref fix) = mp.depends_on_fix {
            o.line(format_args!("    kotlin_fix: {fix}"))?;
        }
        if let Some(ref fix) = mp.groovy_fix {
            o.line(format_args!("    groovy_fix: {fix}"))?;
        }
    }
    for sig in &report.signatures {
        o.line(format_args!(
            "  signature [{}]: {} ({})",
            sig.id, sig.label, sig.source
        ))?;
        o.line(format_args!("    matched: {}", sig.matched_text))?;
        o.line(format_args!("    remediation: {}", sig.remediation))?;
    }
    o.line(format_args!("summary: {}", report.summary))?;
    if full.bytecode_lint_ran {
        let total = full.concurrency_findings.len() + full.gradle_static_findings.len();
        o.line(format_args!(
            "bytecode lint ({total} findings; static hazards in compiled classes, not linked to the failure):"
        ))?;
        for f in &full.concurrency_findings {
            let loc = match (&f.source_file, f.line) {
                (Some(sf), Some(ln)) => format!("{sf}:{ln}"),
                (Some(sf), None) => sf.clone(),
                _ => format!("{}.{}@bci:{}", f.class_name, f.method_name, f.bci),
            };
            o.line(format_args!(
                "  lint [{}] {loc}: {}",
                debug_variant_to_snake_case(&f.kind),
                f.description
            ))?;
        }
        for f in &full.gradle_static_findings {
            let loc = match (&f.source_file, f.line) {
                (Some(sf), Some(ln)) => format!("{sf}:{ln}"),
                (Some(sf), None) => sf.clone(),
                _ => format!("{}.{}@bci:{}", f.class_name, f.method_name, f.bci),
            };
            o.line(format_args!(
                "  lint [gradle_{}] {loc}: {}",
                debug_variant_to_snake_case(&f.kind),
                f.description
            ))?;
        }
    }
    for err in &full.bytecode_errors {
        o.line(format_args!("bytecode error: {err}"))?;
    }
    o.finish(next)
}

/// CLI handler for `rewind why-failed`.
pub fn handle_why_failed(args: &WhyFailedArgs) -> Result<i32> {
    let full = analyze_why_failed_with_options(
        &args.dir,
        args.log.as_deref(),
        &WhyFailedOptions {
            bytecode_lint: args.bytecode_lint,
            ..WhyFailedOptions::default()
        },
    )?;
    let next = build_why_failed_next_pointers(&full.report, &full.failure_causes, args.log.as_deref());
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_why_failed_output(&full, &next, args.json, &mut out)?;
    Ok(0)
}

// ---------------------------------------------------------------------------
// 2. audit-classpath
// ---------------------------------------------------------------------------

/// CLI arguments for `rewind audit-classpath`.
#[derive(Clone, Debug, Args)]
pub struct AuditClasspathArgs {
    /// Explicit classpath string (separated by platform path separator).
    #[arg(long, value_name = "CP")]
    pub cp: Option<String>,

    /// Project directory to discover classpath entries when `--cp` is omitted.
    #[arg(long, value_name = "PATH")]
    pub dir: Option<PathBuf>,

    /// Symbol or class query (`com.example.Foo#bar`). Repeatable.
    #[arg(long = "symbol", value_name = "EXPR")]
    pub symbol: Vec<String>,

    /// JVM linkage error message (`NoSuchMethodError`, `NoClassDefFoundError`, etc.). Repeatable.
    #[arg(long = "error", value_name = "MSG")]
    pub error: Vec<String>,

    /// Include benign metadata files (META-INF/*, module-info.class, LICENSE*, NOTICE*, DEPENDENCIES, COPYRIGHT.txt).
    #[arg(long)]
    pub include_metadata: bool,

    /// Accept a partial audit when some classpath entries are missing or unreadable (e.g. a
    /// not-yet-built output directory). Without it, any such entry makes the result incomplete
    /// (exit 2). A classpath with no readable entry is always exit 2.
    #[arg(long)]
    pub allow_missing: bool,

    /// Text mode: also print every per-resource duplicate record (by default duplicates are
    /// aggregated per winner/shadowed pair; `--json` always includes the full `duplicates` list).
    #[arg(long)]
    pub list_duplicates: bool,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,
}

fn resolve_classpath_entries(args: &AuditClasspathArgs) -> (Vec<PathBuf>, ClasspathSource) {
    if let Some(ref cp) = args.cp {
        let entries: Vec<PathBuf> = std::env::split_paths(cp)
            .filter(|p| !p.as_os_str().is_empty())
            .collect();
        let source = ClasspathSource {
            kind: ClasspathSourceKind::Explicit,
            description: format!("explicit --cp ({} entries)", entries.len()),
            cache_file: None,
            task_path: None,
            notes: Vec::new(),
        };
        (entries, source)
    } else {
        let dir = args.dir.as_deref().unwrap_or_else(|| Path::new("."));
        resolve_project_classpath(dir)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ClasspathBuildTool {
    Gradle,
    Maven,
    Unknown,
}

fn detect_classpath_build_tool(
    args: &AuditClasspathArgs,
    report: &ClasspathAuditReport,
) -> ClasspathBuildTool {
    if report
        .classpath_source
        .as_ref()
        .is_some_and(|s| s.kind == ClasspathSourceKind::CachedGradleProbe)
    {
        return ClasspathBuildTool::Gradle;
    }
    let project_dir = match (&args.cp, &args.dir) {
        (_, Some(d)) => Some(d.as_path()),
        (None, None) => Some(Path::new(".")),
        (Some(_), None) => None,
    };
    if let Some(dir) = project_dir {
        let has = |names: &[&str]| names.iter().any(|n| dir.join(n).is_file());
        if has(&["settings.gradle", "settings.gradle.kts", "build.gradle", "build.gradle.kts"]) {
            return ClasspathBuildTool::Gradle;
        }
        if has(&["pom.xml"]) {
            return ClasspathBuildTool::Maven;
        }
    }
    let entries = report.classpath_entries.iter().map(|e| e.replace('\\', "/"));
    let mut tool = ClasspathBuildTool::Unknown;
    for e in entries {
        if e.contains("/files-2.1/") {
            return ClasspathBuildTool::Gradle;
        }
        if e.contains("/.m2/repository/") {
            tool = ClasspathBuildTool::Maven;
        }
    }
    tool
}

fn entry_file_name(entry: &str) -> &str {
    Path::new(entry)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(entry)
}

/// Compute fix hints and runnable next pointers from the shadowing problems the audit proved.
fn audit_classpath_guidance(
    report: &ClasspathAuditReport,
    tool: ClasspathBuildTool,
) -> (Vec<String>, Vec<String>) {
    // (winner, shadowed copy that is right, why) - resolutions first, then ABI-conflicting pairs.
    let mut problems: Vec<(String, String, String)> = Vec::new();
    for res in &report.resolutions {
        if res.winner_has_member != Some(false) {
            continue;
        }
        let (Some(winner), Some(good)) = (&res.winner_entry, res.entries_with_member.first())
        else {
            continue;
        };
        let member = res.query.member_name.as_deref().unwrap_or("the member");
        problems.push((
            winner.clone(),
            good.clone(),
            format!("lacks {}.{member}, which the shadowed copy has", res.query.class_name),
        ));
    }
    for pair in report.duplicate_pairs.iter().filter(|p| p.abi_differ > 0) {
        problems.push((
            pair.winner_entry.clone(),
            pair.shadowed_entry.clone(),
            format!("has different members than the shadowed copy for {} class(es)", pair.abi_differ),
        ));
    }
    let mut seen = std::collections::BTreeSet::new();
    problems.retain(|(w, s, _)| seen.insert((w.clone(), s.clone())));
    problems.truncate(3);

    let mut hints = Vec::new();
    let mut next: Vec<String> = Vec::new();
    let push = |next: &mut Vec<String>, cmd: String| {
        if !next.contains(&cmd) {
            next.push(cmd);
        }
    };
    let task_path = report
        .classpath_source
        .as_ref()
        .and_then(|s| s.task_path.clone());
    for (winner, good, why) in &problems {
        let (w_file, g_file) = (entry_file_name(winner), entry_file_name(good));
        hints.push(format!(
            "'{w_file}' wins and {why}: put '{g_file}' before '{w_file}' on the runtime classpath, or exclude '{w_file}'."
        ));
        push(
            &mut next,
            format!(
                "rewind diff-artifacts {} {}",
                shell_quote_arg(winner),
                shell_quote_arg(good)
            ),
        );
        let Some(w) = artifact_coordinates(winner) else {
            continue;
        };
        let g = artifact_coordinates(good);
        let target = g
            .as_ref()
            .filter(|g| g.name == w.name)
            .and_then(|g| Some(format!("{}:{}:{}", g.group.as_deref()?, g.name, g.version.as_deref()?)));
        let w_label = match &w.version {
            Some(v) => format!("{}:{v}", w.name),
            None => w.name.clone(),
        };
        match tool {
            ClasspathBuildTool::Gradle => {
                hints.push(match &target {
                    Some(t) => format!(
                        "Gradle: pin one version with a dependency constraint (`dependencies {{ constraints {{ implementation(\"{t}\") }} }}`) or `configurations.all {{ resolutionStrategy.force(\"{t}\") }}`, or exclude the dependency that brings {w_label}; `dependencyInsight` shows which one."
                    ),
                    None => format!(
                        "Gradle: add a dependency constraint or `resolutionStrategy.force` that selects the right version, or exclude the dependency that brings {w_label}; `dependencyInsight` shows which one."
                    ),
                });
                let (prefix, config) = match task_path.as_deref() {
                    Some(t) => {
                        let project = t.rsplit_once(':').map(|(p, _)| p).unwrap_or("");
                        (
                            format!("{project}:"),
                            rewind_core::gradle::derive_runtime_classpath_config(t),
                        )
                    }
                    None => (String::new(), "runtimeClasspath".to_string()),
                };
                push(
                    &mut next,
                    format!(
                        "./gradlew {prefix}dependencyInsight --dependency {} --configuration {config}",
                        shell_quote_arg(&w.name)
                    ),
                );
            }
            ClasspathBuildTool::Maven => {
                hints.push(match &target {
                    Some(t) => format!(
                        "Maven: pin {t} in <dependencyManagement>, or add an <exclusion> for {} on the dependency that brings {w_label}.",
                        w.name
                    ),
                    None => format!(
                        "Maven: pin the right version in <dependencyManagement>, or add an <exclusion> on the dependency that brings {w_label}."
                    ),
                });
                if let Some(group) = &w.group {
                    push(
                        &mut next,
                        format!(
                            "mvn dependency:tree -Dincludes={}",
                            shell_quote_arg(&format!("{group}:{}", w.name))
                        ),
                    );
                }
            }
            ClasspathBuildTool::Unknown => {}
        }
    }
    (hints, next)
}

fn collect_classpath_queries(args: &AuditClasspathArgs) -> Vec<String> {
    args.symbol
        .iter()
        .chain(args.error.iter())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn write_audit_classpath_output(
    report: &ClasspathAuditReport,
    next: &[String],
    json_mode: bool,
    list_duplicates: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json_mode {
        return write_json_report(report, next, out);
    }
    let mut o = Out::new(out);
    let verdict = report.verdict.unwrap_or_else(|| report.compute_verdict(false));
    o.line(format_args!(
        "audit-classpath: verdict={} entries={} readable={} missing={} unreadable={} resources={} duplicates={} conflicting={} identical={} resolutions={}",
        serde_json::to_value(verdict)?.as_str().unwrap_or("?"),
        report.entries_scanned,
        report.readable_entries,
        report.missing_entries,
        report.unreadable_entries,
        report.resources_indexed,
        report.duplicates.len(),
        report.conflicting_duplicates,
        report.identical_duplicates,
        report.resolutions.len()
    ))?;
    if let Some(ref source) = report.classpath_source {
        o.line(format_args!("classpath: {}", source.description))?;
        if let Some(ref file) = source.cache_file {
            o.line(format_args!("  cache: {file} ({} entries; listed in --json)", report.entries_scanned))?;
        }
        if source.kind == ClasspathSourceKind::HeuristicDiscovery {
            for (idx, entry) in report.classpath_entries.iter().enumerate() {
                o.line(format_args!("  [{idx}] {entry}"))?;
            }
        }
        for note in &source.notes {
            o.line(format_args!("  note: {note}"))?;
        }
    }
    for p in &report.entry_problems {
        match p.problem {
            EntryProblemKind::Missing => {
                o.line(format_args!("  missing [{}] {}", p.classpath_index, p.classpath_entry))?
            }
            EntryProblemKind::Unreadable => o.line(format_args!(
                "  unreadable [{}] {}: {}",
                p.classpath_index, p.classpath_entry, p.reason
            ))?,
        }
    }
    let unscanned = report.missing_entries + report.unreadable_entries;
    match verdict {
        ClasspathAuditVerdict::Unusable => o.line(format_args!(
            "error: no readable classpath entry ({} given, {} missing, {} unreadable): nothing was audited",
            report.entries_scanned, report.missing_entries, report.unreadable_entries
        ))?,
        ClasspathAuditVerdict::Incomplete => o.line(format_args!(
            "INCOMPLETE: {unscanned} of {} entries were not scanned; results cover only the readable entries. Fix the classpath, or pass --allow-missing to accept a partial audit.",
            report.entries_scanned
        ))?,
        _ if report.incomplete => o.line(format_args!(
            "warning: partial audit accepted (--allow-missing): {unscanned} of {} entries were not scanned",
            report.entries_scanned
        ))?,
        _ => {}
    }
    for res in &report.resolutions {
        o.line(format_args!(
            "resolution: {} (class_found={}, winner={}, winner_has_member={:?})",
            res.query.raw,
            res.class_found,
            res.winner_entry.as_deref().unwrap_or("<none>"),
            res.winner_has_member
        ))?;
        o.line(format_args!("  diagnosis: {}", res.diagnosis))?;
        for occ in &res.occurrences {
            let role = if occ.is_winner { "winner" } else { "shadowed" };
            o.line(format_args!(
                "  occurrence [{}] {} ({}) has_member={:?}",
                occ.classpath_index, occ.classpath_entry, role, occ.has_member
            ))?;
        }
    }
    let samples = |names: &[String], total: usize| {
        if total > names.len() {
            format!("first {} of {total}: {}", names.len(), names.join(", "))
        } else {
            names.join(", ")
        }
    };
    let conflicting: Vec<_> = report.duplicate_pairs.iter().filter(|p| p.abi_differ > 0).collect();
    if !conflicting.is_empty() {
        o.line(format_args!(
            "conflicting duplicates (the winner shadows a copy with different members):"
        ))?;
        for p in conflicting {
            o.line(format_args!(
                "  [{}] {} shadows [{}] {}: {} of {} duplicate classes differ in members ({} differ in bytes, {} identical; {} other resources differ)",
                p.winner_index, p.winner_entry, p.shadowed_index, p.shadowed_entry,
                p.abi_differ, p.classes, p.classes_differ, p.identical_duplicates, p.resources_differ
            ))?;
            o.line(format_args!("    {}", samples(&p.abi_conflict_samples, p.abi_differ)))?;
        }
    }
    let differing: Vec<_> = report
        .duplicate_pairs
        .iter()
        .filter(|p| p.abi_differ == 0 && p.classes_differ + p.resources_differ > 0)
        .collect();
    if !differing.is_empty() {
        o.line(format_args!(
            "differing duplicates (bytes differ but members match; not a linkage conflict):"
        ))?;
        for p in differing {
            let n = p.classes_differ + p.resources_differ;
            o.line(format_args!(
                "  [{}] {} shadows [{}] {}: {n} of {} duplicates differ in bytes ({} classes, {} resources), {} identical",
                p.winner_index, p.winner_entry, p.shadowed_index, p.shadowed_entry,
                p.duplicates, p.classes_differ, p.resources_differ, p.identical_duplicates
            ))?;
            o.line(format_args!("    {}", samples(&p.differing_samples, n)))?;
        }
    }
    let identical: Vec<_> = report
        .duplicate_pairs
        .iter()
        .filter(|p| p.identical_duplicates == p.duplicates)
        .collect();
    if !identical.is_empty() {
        o.line(format_args!("identical duplicates (same bytes; not a linkage conflict):"))?;
        for p in identical {
            o.line(format_args!(
                "  [{}] {} and [{}] {}: {} identical",
                p.winner_index, p.winner_entry, p.shadowed_index, p.shadowed_entry, p.identical_duplicates
            ))?;
        }
    }
    if !report.duplicates.is_empty() && !list_duplicates {
        o.line(format_args!(
            "  ({} per-resource duplicate records: rerun with --list-duplicates, or see `duplicates` in --json; samples above show at most {DUPLICATE_PAIR_SAMPLE_LIMIT} per pair)",
            report.duplicates.len()
        ))?;
    }
    if list_duplicates && !report.duplicates.is_empty() {
        o.line(format_args!("duplicates:"))?;
    }
    for dup in report.duplicates.iter().filter(|_| list_duplicates) {
        let kind = if dup.is_class { "class" } else { "resource" };
        o.line(format_args!(
            "  duplicate [{kind}] {} bytes_differ={} winner=[{}] {}",
            dup.resource_path,
            dup.bytes_differ,
            dup.winner.classpath_index,
            dup.winner.classpath_entry
        ))?;
        let shadowed_list: Vec<String> = dup
            .shadowed
            .iter()
            .map(|s| format!("[{}] {}", s.classpath_index, s.classpath_entry))
            .collect();
        o.line(format_args!("    shadowed: {}", shadowed_list.join(", ")))?;
        if let Some(ref abi) = dup.abi_diff {
            for copy_diff in &abi.diffs {
                o.line(format_args!(
                    "    abi-diff ({}): missing_methods={} extra_methods={} missing_fields={} extra_fields={}",
                    copy_diff.classpath_entry,
                    copy_diff.missing_methods.len(),
                    copy_diff.extra_methods.len(),
                    copy_diff.missing_fields.len(),
                    copy_diff.extra_fields.len()
                ))?;
            }
        }
    }
    for hint in &report.fix_hints {
        o.line(format_args!("fix: {hint}"))?;
    }
    o.finish(next)
}

/// Run the audit and attach source, verdict, fix hints and next pointers.
fn run_audit_classpath(args: &AuditClasspathArgs) -> Result<(ClasspathAuditReport, Vec<String>)> {
    let (entries, source) = resolve_classpath_entries(args);
    let queries = collect_classpath_queries(args);
    let mut report = audit_classpath_with_options(&entries, &queries, args.include_metadata)?;
    report.classpath_source = Some(source);
    let verdict = report.compute_verdict(args.allow_missing);
    report.verdict = Some(verdict);
    let (hints, next) = match verdict {
        ClasspathAuditVerdict::Conflict => {
            audit_classpath_guidance(&report, detect_classpath_build_tool(args, &report))
        }
        _ => (Vec::new(), Vec::new()),
    };
    report.fix_hints = hints;
    Ok((report, next))
}

/// CLI handler for `rewind audit-classpath`. Exit: 0 clean, 1 conflict, 2 incomplete/unusable.
pub fn handle_audit_classpath(args: &AuditClasspathArgs) -> Result<i32> {
    let (report, next) = run_audit_classpath(args)?;
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_audit_classpath_output(&report, &next, args.json, args.list_duplicates, &mut out)?;
    Ok(report
        .verdict
        .unwrap_or(ClasspathAuditVerdict::Unusable)
        .exit_code())
}

// ---------------------------------------------------------------------------
// 3. bisect-tasks
// ---------------------------------------------------------------------------

/// CLI arguments for `rewind bisect-tasks`.
#[derive(Clone, Debug, Args)]
pub struct BisectTasksArgs {
    /// Gradle project directory.
    #[arg(long, default_value = ".", value_name = "PATH")]
    pub dir: PathBuf,

    /// Known passing task execution order (comma-separated list).
    #[arg(long, value_delimiter = ',', value_name = "LIST")]
    pub passing_order: Option<Vec<String>>,

    /// Known failing task execution order (comma-separated list).
    #[arg(long, value_delimiter = ',', value_name = "LIST")]
    pub failing_order: Option<Vec<String>>,

    /// Output file path(s) to hash for non-determinism checks.
    #[arg(long = "output-file", value_name = "PATH")]
    pub output_file: Vec<String>,

    /// Extra Gradle CLI arguments.
    #[arg(long = "gradle-arg", value_name = "ARG")]
    pub gradle_arg: Vec<String>,

    /// Number of randomized seeds when discovering passing/failing orders.
    #[arg(long, default_value_t = 10, value_name = "N")]
    pub seeds: u64,

    /// Maximum Gradle invocations permitted during bisection.
    #[arg(long, default_value_t = 30, value_name = "N")]
    pub max_runs: usize,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,

    /// Workspace/keypoint snapshot acceleration options.
    #[command(flatten, next_help_heading = "Snapshot Options")]
    pub snapshot: SnapshotCliArgs,

    /// Gradle tasks to bisect.
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "TASKS",
        help_heading = "Arguments"
    )]
    pub tasks: Vec<String>,
}

fn normalize_order_list(raw: Option<&Vec<String>>) -> Option<Vec<String>> {
    let items: Vec<String> = raw?
        .iter()
        .flat_map(|s| s.split(|c: char| c == ',' || c.is_whitespace()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    if items.is_empty() {
        None
    } else {
        Some(items)
    }
}

fn build_bisect_tasks_next_pointers(report: &BisectTasksReport) -> Vec<String> {
    if report.critical_pair.is_some() {
        vec![
            "rewind check-build --seeds 10".to_string(),
            "rewind why-failed".to_string(),
            "rewind verify-cache".to_string(),
        ]
    } else {
        vec![
            "rewind check-build --seeds 10".to_string(),
            "rewind why-failed".to_string(),
        ]
    }
}

fn write_bisect_tasks_output(
    report: &BisectTasksReport,
    next: &[String],
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json_mode {
        return write_json_report(report, next, out);
    }
    let mut o = Out::new(out);
    o.line(format_args!(
        "bisect-tasks: status={} runs={} cache_hits={} truncated={}",
        report.status, report.runs_executed, report.cache_hits, report.truncated_by_budget
    ))?;
    if !report.minimal_subset.is_empty() {
        o.line(format_args!(
            "minimal_subset: {}",
            report.minimal_subset.join(" ")
        ))?;
    }
    if let Some(ref cp) = report.critical_pair {
        o.line(format_args!(
            "critical_pair: {} -> {}",
            cp.producer_before_in_pass, cp.consumer_after_in_pass
        ))?;
        o.line(format_args!("kotlin_fix: {}", cp.kotlin_fix))?;
        o.line(format_args!("groovy_fix: {}", cp.groovy_fix))?;
    }
    o.line(format_args!(
        "lazy_config_note: {}",
        report.lazy_config_note
    ))?;
    if let Some(ref excerpt) = report.failure_excerpt {
        o.line(format_args!("failure_excerpt: {excerpt}"))?;
    }
    if let Some(ref st) = report.snapshot_stats {
        o.line(format_args!(
            "snapshot_stats: cow_clones={} prefix_hits={} suffix_only_runs={} total_clone_ms={}",
            st.cow_clones, st.prefix_hits, st.suffix_only_runs, st.total_clone_ms
        ))?;
    }
    o.line(format_args!("diagnosis: {}", report.diagnosis))?;
    o.finish(next)
}

/// CLI handler for `rewind bisect-tasks`.
pub fn handle_bisect_tasks(args: &BisectTasksArgs) -> Result<i32> {
    let cfg = BisectTasksConfig {
        project_dir: args.dir.to_string_lossy().into_owned(),
        tasks: args.tasks.clone(),
        passing_order: normalize_order_list(args.passing_order.as_ref()),
        failing_order: normalize_order_list(args.failing_order.as_ref()),
        output_files: args.output_file.clone(),
        gradle_args: args.gradle_arg.clone(),
        check_seeds: args.seeds,
        base_seed: 0,
        max_runs: args.max_runs,
        snapshot: args.snapshot.to_run_config(),
    };
    let report = run_bisect_tasks(&cfg)?;
    let next = build_bisect_tasks_next_pointers(&report);
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_bisect_tasks_output(&report, &next, args.json, &mut out)?;
    Ok(if report.critical_pair.is_some() {
        1
    } else {
        0
    })
}

// ---------------------------------------------------------------------------
// 4. verify-cache
// ---------------------------------------------------------------------------

/// CLI arguments for `rewind verify-cache`.
#[derive(Clone, Debug, Args)]
pub struct VerifyCacheArgs {
    /// Gradle project directory.
    #[arg(long, default_value = ".", value_name = "PATH")]
    pub dir: PathBuf,

    /// Specific output paths (relative to project dir) to compare.
    #[arg(long = "output-path", value_name = "PATH")]
    pub output_path: Vec<String>,

    /// Extra Gradle CLI arguments.
    #[arg(long = "gradle-arg", value_name = "ARG")]
    pub gradle_arg: Vec<String>,

    /// Maximum entry diffs per artifact comparison.
    #[arg(long, default_value_t = 64, value_name = "N")]
    pub max_entries: usize,

    /// NOT SUPPORTED by verify-cache (rejected with exit 2): this command has no VM
    /// execution path. Use `rewind audit-relocatability --vm-matrix` for the cross-OS matrix.
    #[arg(long)]
    pub vm_matrix: bool,

    /// NOT SUPPORTED by verify-cache (rejected with exit 2); see
    /// `rewind audit-relocatability --vm-matrix --criu-vm <NAME>`.
    #[arg(long, value_name = "NAME")]
    pub criu_vm: Option<String>,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,

    /// Gradle tasks to verify (defaults to `build`).
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, value_name = "TASKS")]
    pub tasks: Vec<String>,
}

fn build_verify_cache_next_pointers(report: &VerifyCacheReport) -> Vec<String> {
    if report.relocatable {
        vec![
            "rewind audit-relocatability".to_string(),
            "rewind ls".to_string(),
        ]
    } else if report.verdict == CacheRelocationVerdict::Inconclusive {
        vec![
            "rewind verify-cache --output-path <PATH> <cacheable-task>".to_string(),
            "rewind audit-relocatability".to_string(),
        ]
    } else {
        vec![
            "rewind diff-artifacts".to_string(),
            "rewind suggest-task-annotations".to_string(),
            "rewind diff-build-inputs".to_string(),
        ]
    }
}

fn write_verify_cache_output(
    report: &VerifyCacheReport,
    next: &[String],
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json_mode {
        return write_json_report(report, next, out);
    }
    let mut o = Out::new(out);
    o.line(format_args!(
        "verify-cache: verdict={} relocatable={} from_cache_observed={} embedded_absolute_path={} cache_entries_stored={} compared_outputs={} identical_outputs={}",
        serde_json::to_value(report.verdict)?.as_str().unwrap_or("?"),
        report.relocatable,
        report.from_cache_observed,
        report.embedded_absolute_path,
        report.cache_entries_stored,
        report.compared_outputs,
        report.identical_outputs
    ))?;
    if let Some(ref reason) = report.verdict_reason {
        o.line(format_args!("  reason: {reason}"))?;
    }
    for run in &report.runs {
        let cached = if run.from_cache_tasks.is_empty() {
            "<none>".to_string()
        } else {
            run.from_cache_tasks.join(", ")
        };
        o.line(format_args!(
            "  run [{}]: exit_code={} from_cache=[{}] work_dir={}",
            run.label, run.exit_code, cached, run.work_dir
        ))?;
    }
    write_output_artifact_diffs(&mut o, &report.diffs)?;
    write_categories_and_remediations(&mut o, &report.categories, &report.remediations)?;
    if let Some(ref detail) = report.failure_detail {
        o.line(format_args!("failure: {detail}"))?;
    }
    o.line(format_args!("summary: {}", report.summary))?;
    o.finish(next)
}

/// CLI handler for `rewind verify-cache`.
pub fn handle_verify_cache(args: &VerifyCacheArgs) -> Result<i32> {
    if let Some(msg) =
        unsupported_vm_flags_error("verify-cache", args.vm_matrix, args.criu_vm.as_deref())
    {
        eprintln!("{msg}");
        return Ok(2);
    }
    let output_paths = if args.dir.is_dir() && !args.output_path.is_empty() {
        relativize_output_paths(&args.dir, &args.output_path)?
    } else {
        args.output_path.clone()
    };
    let cfg = VerifyCacheConfig {
        project_dir: args.dir.clone(),
        tasks: default_tasks(&args.tasks),
        output_paths,
        gradle_args: args.gradle_arg.clone(),
        max_diff_entries: args.max_entries,
    };
    let report = verify_build_cache(&cfg)?;
    let next = build_verify_cache_next_pointers(&report);
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_verify_cache_output(&report, &next, args.json, &mut out)?;
    Ok(verify_cache_exit_code(&report))
}

/// `--vm-matrix` / `--criu-vm` are accepted by several build commands, but only
/// `audit-relocatability` has a VM-matrix execution path. Refuse instead of silently running
/// on the host (exit 2).
fn unsupported_vm_flags_error(command: &str, vm_matrix: bool, criu_vm: Option<&str>) -> Option<String> {
    let flag = if vm_matrix {
        "--vm-matrix".to_string()
    } else {
        format!("--criu-vm {}", criu_vm?)
    };
    Some(format!(
        "error: `rewind {command}` does not support {flag}: it has no VM execution path and would only run on this host. \
         Run `rewind audit-relocatability --vm-matrix [--criu-vm <NAME>]` for the cross-OS relocatability matrix."
    ))
}

/// 0 = relocatable, 1 = not relocatable / not reproducible, 2 = inconclusive (nothing proven).
fn verify_cache_exit_code(report: &VerifyCacheReport) -> i32 {
    match report.verdict {
        CacheRelocationVerdict::Relocatable if report.relocatable => 0,
        CacheRelocationVerdict::Inconclusive => 2,
        _ => 1,
    }
}

// ---------------------------------------------------------------------------
// 5. verify-inputs
// ---------------------------------------------------------------------------

/// Sandbox isolation mechanism for `rewind verify-inputs`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum SandboxModeChoice {
    Auto,
    Symlink,
    #[value(name = "sandbox-exec")]
    SandboxExec,
    Bwrap,
}

impl From<SandboxModeChoice> for SandboxMode {
    fn from(choice: SandboxModeChoice) -> Self {
        match choice {
            SandboxModeChoice::Auto => SandboxMode::Auto,
            SandboxModeChoice::Symlink => SandboxMode::Symlink,
            SandboxModeChoice::SandboxExec => SandboxMode::SandboxExec,
            SandboxModeChoice::Bwrap => SandboxMode::Bwrap,
        }
    }
}

/// CLI arguments for `rewind verify-inputs`.
#[derive(Clone, Debug, Args)]
pub struct VerifyInputsArgs {
    /// Gradle project directory.
    #[arg(long, default_value = ".", value_name = "PATH")]
    pub dir: PathBuf,

    /// Optional `cache-fingerprints.json` or `task-io-manifest.json` path.
    #[arg(long, value_name = "PATH")]
    pub fingerprints: Option<PathBuf>,

    /// Sandbox mode (`auto`, `symlink`, `sandbox-exec`, or `bwrap`).
    #[arg(long, value_enum, default_value_t = SandboxModeChoice::Auto)]
    pub sandbox: SandboxModeChoice,

    /// Extra project-relative or absolute paths to allow inside the sandbox.
    #[arg(long = "allow", value_name = "PATH")]
    pub allow: Vec<PathBuf>,

    /// Extra Gradle CLI arguments.
    #[arg(long = "gradle-arg", value_name = "ARG")]
    pub gradle_arg: Vec<String>,

    /// Execute task inside a read-only allowlist VM / Linux namespace.
    #[arg(long)]
    pub vm: bool,

    /// Drop non-loopback network in VM/netns after dependency warmup.
    #[arg(long)]
    pub vm_offline: bool,

    /// Lima/VM instance name for `--vm` / `--vm-offline`.
    #[arg(long, value_name = "NAME")]
    pub criu_vm: Option<String>,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,

    /// Target Gradle task to verify (e.g. `:compileJava`).
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, value_name = "TASK")]
    pub task: Vec<String>,
}

fn build_verify_inputs_next_pointers(report: &VerifyInputsReport) -> Vec<String> {
    if report.passed {
        vec![
            "rewind verify-normalizers".to_string(),
            "rewind verify-cache".to_string(),
        ]
    } else {
        vec![
            "rewind suggest-task-annotations".to_string(),
            "rewind verify-cache".to_string(),
            "rewind why-failed".to_string(),
        ]
    }
}

fn write_verify_inputs_output(
    report: &VerifyInputsReport,
    next: &[String],
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json_mode {
        return write_json_report(report, next, out);
    }
    let mut o = Out::new(out);
    o.line(format_args!(
        "verify-inputs: task={} passed={} exit_code={} sandbox={:?} manifest={}",
        report.task,
        report.passed,
        report.exit_code,
        report.sandbox_mode_used,
        report.manifest_source
    ))?;
    o.line(format_args!(
        "declared inputs ({}):",
        report.declared_inputs.len()
    ))?;
    for inp in &report.declared_inputs {
        o.line(format_args!("  declared: {inp}"))?;
    }
    o.line(format_args!(
        "missing undeclared inputs ({}):",
        report.missing_inputs.len()
    ))?;
    for m in &report.missing_inputs {
        o.line(format_args!(
            "  missing: {} (exists_in_project={})",
            m.missing_path, m.exists_in_project
        ))?;
        o.line(format_args!("    fix: {}", m.suggested_fix))?;
    }
    for fix in &report.suggested_fixes {
        if !report
            .missing_inputs
            .iter()
            .any(|m| m.suggested_fix == *fix)
        {
            o.line(format_args!("  fix: {fix}"))?;
        }
    }
    if let Some(ref note) = report.vm_isolation_note {
        o.line(format_args!("vm_isolation_note: {note}"))?;
    }
    if report.inconclusive {
        o.line(format_args!("inconclusive: true"))?;
    }
    o.line(format_args!("summary: {}", report.summary))?;
    o.finish(next)
}

fn split_verify_inputs_task_and_flags(
    raw_tokens: &[String],
    extra_gradle_args: &[String],
) -> (String, Vec<String>) {
    let mut task_tokens = Vec::new();
    let mut gradle_args = extra_gradle_args.to_vec();
    let mut i = 0usize;
    while i < raw_tokens.len() {
        let tok = &raw_tokens[i];
        if tok == "--" {
            i += 1;
            continue;
        }
        if matches!(
            tok.as_str(),
            "-x" | "--exclude-task" | "-I" | "--init-script" | "-p" | "--project-dir"
        ) {
            gradle_args.push(tok.clone());
            if let Some(next) = raw_tokens.get(i + 1) {
                gradle_args.push(next.clone());
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if tok.starts_with('-') {
            gradle_args.push(tok.clone());
        } else {
            task_tokens.push(tok.clone());
        }
        i += 1;
    }
    (task_tokens.join(" ").trim().to_string(), gradle_args)
}

/// 0 = passed, 1 = failed, 2 = inconclusive (execution suppressed or task did not run actions).
fn verify_inputs_exit_code(report: &VerifyInputsReport) -> i32 {
    if report.passed {
        0
    } else if report.inconclusive {
        2
    } else {
        1
    }
}

/// CLI handler for `rewind verify-inputs`.
pub fn handle_verify_inputs(args: &VerifyInputsArgs) -> Result<i32> {
    let (task, gradle_args) =
        split_verify_inputs_task_and_flags(&args.task, &args.gradle_arg);
    let cfg = VerifyInputsConfig {
        project_dir: args.dir.clone(),
        task,
        fingerprints_path: args.fingerprints.clone(),
        sandbox_mode: args.sandbox.into(),
        gradle_args,
        extra_allowed_paths: args.allow.clone(),
        use_vm: args.vm,
        vm_offline: args.vm_offline,
        criu_vm: args.criu_vm.clone(),
    };
    let report = verify_task_inputs(&cfg)?;
    let next = build_verify_inputs_next_pointers(&report);
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_verify_inputs_output(&report, &next, args.json, &mut out)?;
    Ok(verify_inputs_exit_code(&report))
}

// ---------------------------------------------------------------------------
// 6. verify-normalizers
// ---------------------------------------------------------------------------

/// CLI arguments for `rewind verify-normalizers`.
#[derive(Clone, Debug, Args)]
pub struct VerifyNormalizersArgs {
    /// Gradle project directory.
    #[arg(long, default_value = ".", value_name = "PATH")]
    pub dir: PathBuf,

    /// Specific input file(s) to probe for normalizer blindspots.
    #[arg(long = "input", value_name = "PATH")]
    pub input: Vec<String>,

    /// Specific output paths to compare after clean rebuilds.
    #[arg(long = "output-path", value_name = "PATH")]
    pub output_path: Vec<String>,

    /// Extra Gradle CLI arguments.
    #[arg(long = "gradle-arg", value_name = "ARG")]
    pub gradle_arg: Vec<String>,

    /// Maximum entry diffs per artifact comparison.
    #[arg(long, default_value_t = 64, value_name = "N")]
    pub max_entries: usize,

    /// NOT SUPPORTED by verify-normalizers (rejected with exit 2): this command has no VM
    /// execution path. Use `rewind audit-relocatability --vm-matrix` for the cross-OS matrix.
    #[arg(long)]
    pub vm_matrix: bool,

    /// NOT SUPPORTED by verify-normalizers (rejected with exit 2); see
    /// `rewind audit-relocatability --vm-matrix --criu-vm <NAME>`.
    #[arg(long, value_name = "NAME")]
    pub criu_vm: Option<String>,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,

    /// Gradle tasks to probe (defaults to `build`).
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, value_name = "TASKS")]
    pub tasks: Vec<String>,
}

fn build_verify_normalizers_next_pointers(report: &VerifyNormalizersReport) -> Vec<String> {
    if report.passed {
        vec![
            "rewind fuzz-inputs".to_string(),
            "rewind verify-cache".to_string(),
        ]
    } else {
        vec![
            "rewind suggest-task-annotations".to_string(),
            "rewind fuzz-inputs".to_string(),
            "rewind verify-cache".to_string(),
        ]
    }
}

fn write_verify_normalizers_output(
    report: &VerifyNormalizersReport,
    next: &[String],
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json_mode {
        return write_json_report(report, next, out);
    }
    let mut o = Out::new(out);
    o.line(format_args!(
        "verify-normalizers: passed={} mutations_tested={} blindspots_found={}",
        report.passed, report.mutations_tested, report.blindspots_found
    ))?;
    for f in &report.findings {
        let cats = if f.diff_categories.is_empty() {
            String::new()
        } else {
            format!(" categories=[{}]", format_categories(&f.diff_categories))
        };
        o.line(format_args!(
            "  blindspot [{:?}] {} file={}{} - {}",
            f.mutation_kind, f.task_path, f.mutated_file, cats, f.detail
        ))?;
        o.line(format_args!("    remediation: {}", f.remediation))?;
    }
    o.line(format_args!("summary: {}", report.summary))?;
    o.finish(next)
}

/// CLI handler for `rewind verify-normalizers`.
pub fn handle_verify_normalizers(args: &VerifyNormalizersArgs) -> Result<i32> {
    if let Some(msg) =
        unsupported_vm_flags_error("verify-normalizers", args.vm_matrix, args.criu_vm.as_deref())
    {
        eprintln!("{msg}");
        return Ok(2);
    }
    let cfg = VerifyNormalizersConfig {
        project_dir: args.dir.clone(),
        tasks: default_tasks(&args.tasks),
        target_inputs: args.input.clone(),
        output_paths: args.output_path.clone(),
        mutations: NormalizerMutationKind::all(),
        gradle_args: args.gradle_arg.clone(),
        max_diff_entries: args.max_entries,
    };
    let report = verify_normalizers(&cfg)?;
    let next = build_verify_normalizers_next_pointers(&report);
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_verify_normalizers_output(&report, &next, args.json, &mut out)?;
    Ok(if report.passed { 0 } else { 1 })
}

// ---------------------------------------------------------------------------
// 7. fuzz-inputs
// ---------------------------------------------------------------------------

/// CLI arguments for `rewind fuzz-inputs`.
#[derive(Clone, Debug, Args)]
pub struct FuzzInputsArgs {
    /// Gradle project directory.
    #[arg(long, default_value = ".", value_name = "PATH")]
    pub dir: PathBuf,

    /// Specific input file(s) to fuzz.
    #[arg(long = "input", value_name = "PATH")]
    pub input: Vec<String>,

    /// Specific output paths to compare.
    #[arg(long = "output-path", value_name = "PATH")]
    pub output_path: Vec<String>,

    /// Deterministic PRNG seed for SplitMix64 input mutations.
    #[arg(long, default_value_t = 1, value_name = "U64")]
    pub seed: u64,

    /// Number of fuzz iterations to execute.
    #[arg(long, default_value_t = 5, value_name = "N")]
    pub iterations: usize,

    /// Extra Gradle CLI arguments.
    #[arg(long = "gradle-arg", value_name = "ARG")]
    pub gradle_arg: Vec<String>,

    /// Maximum entry diffs per artifact comparison.
    #[arg(long, default_value_t = 64, value_name = "N")]
    pub max_entries: usize,

    /// NOT SUPPORTED by fuzz-inputs (rejected with exit 2): this command has no VM
    /// execution path. Use `rewind audit-relocatability --vm-matrix` for the cross-OS matrix.
    #[arg(long)]
    pub vm_matrix: bool,

    /// NOT SUPPORTED by fuzz-inputs (rejected with exit 2); see
    /// `rewind audit-relocatability --vm-matrix --criu-vm <NAME>`.
    #[arg(long, value_name = "NAME")]
    pub criu_vm: Option<String>,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,

    /// Gradle tasks to fuzz (defaults to `build`).
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, value_name = "TASKS")]
    pub tasks: Vec<String>,
}

fn build_fuzz_inputs_next_pointers(report: &FuzzInputsReport) -> Vec<String> {
    if report.passed {
        vec![
            "rewind verify-normalizers".to_string(),
            "rewind verify-cache".to_string(),
        ]
    } else {
        vec![
            "rewind verify-normalizers".to_string(),
            "rewind suggest-task-annotations".to_string(),
            "rewind verify-inputs".to_string(),
        ]
    }
}

fn write_fuzz_inputs_output(
    report: &FuzzInputsReport,
    next: &[String],
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json_mode {
        return write_json_report(report, next, out);
    }
    let mut o = Out::new(out);
    o.line(format_args!(
        "fuzz-inputs: passed={} seed={} iterations={} stale_cache_bugs={}",
        report.passed, report.seed, report.iterations_run, report.stale_cache_bugs
    ))?;
    for r in &report.results {
        let marker = if r.stale_cache_bug {
            "STALE-CACHE"
        } else {
            "ok"
        };
        o.line(format_args!(
            "  iter #{} [{marker}] (seed={}): file={} mutation={} outcome={} identical={}",
            r.iteration,
            r.derived_seed,
            r.mutated_file,
            r.mutation_description,
            r.incremental_outcome,
            r.outputs_identical
        ))?;
        if r.stale_cache_bug || !r.outputs_identical {
            o.line(format_args!("    diff: {}", r.diff_summary))?;
        }
    }
    o.line(format_args!("summary: {}", report.summary))?;
    o.finish(next)
}

/// CLI handler for `rewind fuzz-inputs`.
pub fn handle_fuzz_inputs(args: &FuzzInputsArgs) -> Result<i32> {
    if let Some(msg) =
        unsupported_vm_flags_error("fuzz-inputs", args.vm_matrix, args.criu_vm.as_deref())
    {
        eprintln!("{msg}");
        return Ok(2);
    }
    let cfg = FuzzInputsConfig {
        project_dir: args.dir.clone(),
        tasks: default_tasks(&args.tasks),
        target_inputs: args.input.clone(),
        output_paths: args.output_path.clone(),
        seed: args.seed,
        iterations: args.iterations,
        gradle_args: args.gradle_arg.clone(),
        max_diff_entries: args.max_entries,
    };
    let report = fuzz_task_inputs(&cfg)?;
    let next = build_fuzz_inputs_next_pointers(&report);
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_fuzz_inputs_output(&report, &next, args.json, &mut out)?;
    Ok(if report.passed { 0 } else { 1 })
}

// ---------------------------------------------------------------------------
// 8. audit-relocatability
// ---------------------------------------------------------------------------

/// CLI arguments for `rewind audit-relocatability`.
#[derive(Clone, Debug, Args)]
pub struct AuditRelocatabilityArgs {
    /// Gradle project directory.
    #[arg(long, default_value = ".", value_name = "PATH")]
    pub dir: PathBuf,

    /// Specific output paths to compare between workspaces.
    #[arg(long = "output-path", value_name = "PATH")]
    pub output_path: Vec<String>,

    /// Extra Gradle CLI arguments.
    #[arg(long = "gradle-arg", value_name = "ARG")]
    pub gradle_arg: Vec<String>,

    /// Maximum entry diffs per artifact comparison.
    #[arg(long, default_value_t = 64, value_name = "N")]
    pub max_entries: usize,

    /// Run cross-OS APFS vs Linux ext4 + TZ/LC_ALL/umask/path-depth matrix.
    #[arg(long)]
    pub vm_matrix: bool,

    /// Lima/VM instance name for `--vm-matrix`.
    #[arg(long, value_name = "NAME")]
    pub criu_vm: Option<String>,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,

    /// Gradle tasks to audit (defaults to `build`).
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, value_name = "TASKS")]
    pub tasks: Vec<String>,
}

fn build_audit_relocatability_next_pointers(
    report: &AuditRelocatabilityReport,
    dir: &Path,
    tasks: &[String],
) -> Vec<String> {
    let dir_arg = shell_quote_arg(&dir.to_string_lossy());
    let task_args = tasks
        .iter()
        .map(|t| shell_quote_arg(t))
        .collect::<Vec<_>>()
        .join(" ");
    let verify_cache = format!("rewind verify-cache --dir {dir_arg} -- {task_args}");
    match report.verdict {
        CacheRelocationVerdict::Relocatable => vec![verify_cache, "rewind ls".to_string()],
        CacheRelocationVerdict::Inconclusive => vec![
            format!("rewind audit-relocatability --dir {dir_arg} --output-path <PATH> -- {task_args}"),
            verify_cache,
        ],
        _ => vec![
            format!("rewind suggest-task-annotations --dir {dir_arg}"),
            verify_cache,
        ],
    }
}

fn write_audit_relocatability_output(
    report: &AuditRelocatabilityReport,
    next: &[String],
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json_mode {
        return write_json_report(report, next, out);
    }
    let mut o = Out::new(out);
    o.line(format_args!(
        "audit-relocatability: verdict={} relocatable={} embedded_absolute_path={} compared_outputs={} exit_codes=({}, {})",
        serde_json::to_value(report.verdict)?.as_str().unwrap_or("?"),
        report.relocatable,
        report.embedded_absolute_path,
        report.compared_outputs,
        report.exit_code_a,
        report.exit_code_b
    ))?;
    if let Some(ref reason) = report.verdict_reason {
        o.line(format_args!("  reason: {reason}"))?;
    }
    o.line(format_args!(
        "workspaces: {} vs {}",
        report.dir_a, report.dir_b
    ))?;
    write_output_artifact_diffs(&mut o, &report.diffs)?;
    write_categories_and_remediations(&mut o, &report.categories, &report.remediations)?;
    if let Some(ref m) = report.vm_matrix_report {
        o.line(format_args!(
            "vm_matrix: cells={} relocatable={} case_collisions={}",
            m.cells.len(),
            m.relocatable,
            m.case_sensitivity_collisions.len()
        ))?;
        for col in &m.case_sensitivity_collisions {
            o.line(format_args!(
                "  case_collision [{}]: {}",
                col.lower_key,
                col.variants.join(", ")
            ))?;
        }
    }
    o.line(format_args!("summary: {}", report.summary))?;
    o.finish(next)
}

/// CLI handler for `rewind audit-relocatability`.
pub fn handle_audit_relocatability(args: &AuditRelocatabilityArgs) -> Result<i32> {
    let cfg = AuditRelocatabilityConfig {
        project_dir: args.dir.clone(),
        tasks: default_tasks(&args.tasks),
        output_paths: args.output_path.clone(),
        gradle_args: args.gradle_arg.clone(),
        max_diff_entries: args.max_entries,
        vm_matrix: args.vm_matrix,
        criu_vm: args.criu_vm.clone(),
    };
    let report = audit_relocatability(&cfg)?;
    let next = build_audit_relocatability_next_pointers(&report, &args.dir, &cfg.tasks);
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_audit_relocatability_output(&report, &next, args.json, &mut out)?;
    Ok(audit_relocatability_exit_code(&report))
}

/// 0 = relocatable, 1 = path-dependent outputs, 2 = inconclusive (no outputs compared).
fn audit_relocatability_exit_code(report: &AuditRelocatabilityReport) -> i32 {
    match report.verdict {
        CacheRelocationVerdict::Relocatable if report.relocatable => 0,
        CacheRelocationVerdict::Inconclusive => 2,
        _ => 1,
    }
}

// ---------------------------------------------------------------------------
// 9. diff-build-inputs
// ---------------------------------------------------------------------------

/// CLI arguments for `rewind diff-build-inputs`.
#[derive(Clone, Debug, Args)]
pub struct DiffBuildInputsArgs {
    /// Gradle project directory.
    #[arg(long, default_value = ".", value_name = "PATH")]
    pub dir: PathBuf,

    /// Baseline fingerprint file (defaults to `build/reports/rewind/cache-fingerprints.prev.json`).
    #[arg(long, value_name = "PATH")]
    pub baseline: Option<PathBuf>,

    /// Current fingerprint file (defaults to `build/reports/rewind/cache-fingerprints.json`).
    #[arg(long, value_name = "PATH")]
    pub current: Option<PathBuf>,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,
}

fn build_diff_build_inputs_next_pointers(report: &DiffBuildInputsReport) -> Vec<String> {
    if report.absolute_path_leaks_count > 0 || report.tasks_with_changes > 0 {
        vec![
            "rewind suggest-task-annotations".to_string(),
            "rewind verify-cache".to_string(),
            "rewind why-failed".to_string(),
        ]
    } else {
        vec![
            "rewind verify-cache".to_string(),
            "rewind why-failed".to_string(),
        ]
    }
}

fn write_diff_build_inputs_output(
    report: &DiffBuildInputsReport,
    next: &[String],
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json_mode {
        return write_json_report(report, next, out);
    }
    let mut o = Out::new(out);
    o.line(format_args!(
        "diff-build-inputs: total_tasks={} changed={} files={} props={} deps={} abs_path_leaks={}",
        report.total_tasks,
        report.tasks_with_changes,
        report.changed_input_files_count,
        report.changed_input_properties_count,
        report.changed_dependencies_count,
        report.absolute_path_leaks_count
    ))?;
    for t in &report.task_diffs {
        o.line(format_args!(
            "  task {} [{}] outcome={}",
            t.task_path, t.status, t.outcome
        ))?;
        if let Some(ref mk) = t.explain_miss_kind {
            o.line(format_args!(
                "    cache_miss [{}]: {}",
                mk,
                t.explain_summary.as_deref().unwrap_or("")
            ))?;
        }
        for f in &t.changed_input_files {
            o.line(format_args!("    file [{}]: {}", f.change_kind, f.path))?;
        }
        for p in &t.changed_input_properties {
            o.line(format_args!(
                "    prop [{}]: {} ({} -> {})",
                p.change_kind,
                p.key,
                p.previous_value.as_deref().unwrap_or("<none>"),
                p.current_value.as_deref().unwrap_or("<none>")
            ))?;
        }
        for d in &t.changed_dependencies {
            o.line(format_args!(
                "    dep [{}]: {}",
                d.change_kind, d.coordinate
            ))?;
        }
        for l in &t.absolute_path_leaks {
            o.line(format_args!(
                "    abs_path_leak [{}]: {}={}",
                l.matched_kind, l.property_key, l.value
            ))?;
        }
    }
    o.line(format_args!("summary: {}", report.summary))?;
    o.finish(next)
}

/// CLI handler for `rewind diff-build-inputs`.
pub fn handle_diff_build_inputs(args: &DiffBuildInputsArgs) -> Result<i32> {
    let report = diff_build_inputs(
        &args.dir,
        args.baseline.as_deref(),
        args.current.as_deref(),
    )?;
    let next = build_diff_build_inputs_next_pointers(&report);
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_diff_build_inputs_output(&report, &next, args.json, &mut out)?;
    Ok(0)
}

// ---------------------------------------------------------------------------
// 10. suggest-task-annotations
// ---------------------------------------------------------------------------

/// CLI arguments for `rewind suggest-task-annotations`.
#[derive(Clone, Debug, Args)]
pub struct SuggestTaskAnnotationsArgs {
    /// Gradle project directory.
    #[arg(long, default_value = ".", value_name = "PATH")]
    pub dir: PathBuf,

    /// Optional `hermeticity-report.json` path.
    #[arg(long, value_name = "PATH")]
    pub hermeticity: Option<PathBuf>,

    /// Optional `cache-fingerprints.json` path.
    #[arg(long, value_name = "PATH")]
    pub fingerprints: Option<PathBuf>,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,
}

fn build_suggest_task_annotations_next_pointers() -> Vec<String> {
    vec![
        "rewind verify-inputs".to_string(),
        "rewind verify-cache".to_string(),
        "rewind audit-relocatability".to_string(),
    ]
}

fn write_suggest_task_annotations_output(
    report: &SuggestAnnotationsReport,
    next: &[String],
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json_mode {
        return write_json_report(report, next, out);
    }
    let mut o = Out::new(out);
    o.line(format_args!(
        "suggest-task-annotations: total={}",
        report.total_suggestions
    ))?;
    for s in &report.suggestions {
        o.line(format_args!(
            "  task {} [{}] {}",
            s.task_path, s.finding_kind, s.annotation
        ))?;
        o.line(format_args!("    reason: {}", s.reason))?;
        o.line(format_args!("    kotlin:\n{}", s.kotlin_snippet))?;
        o.line(format_args!("    groovy:\n{}", s.groovy_snippet))?;
    }
    o.line(format_args!("summary: {}", report.summary))?;
    o.finish(next)
}

/// CLI handler for `rewind suggest-task-annotations`.
pub fn handle_suggest_task_annotations(args: &SuggestTaskAnnotationsArgs) -> Result<i32> {
    let report = suggest_task_annotations(
        &args.dir,
        args.hermeticity.as_deref(),
        args.fingerprints.as_deref(),
    )?;
    let next = build_suggest_task_annotations_next_pointers();
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_suggest_task_annotations_output(&report, &next, args.json, &mut out)?;
    Ok(0)
}

// ---------------------------------------------------------------------------
// 11. bisect-change
// ---------------------------------------------------------------------------

/// CLI arguments for `rewind bisect-change`.
#[derive(Clone, Debug, Args)]
pub struct BisectChangeArgs {
    /// Git repository directory.
    #[arg(long, default_value = ".", value_name = "PATH")]
    pub dir: PathBuf,

    /// Known good git revision (commit, tag, or branch).
    #[arg(long, value_name = "REV")]
    pub good: String,

    /// Known bad git revision.
    #[arg(long, default_value = "HEAD", value_name = "REV")]
    pub bad: String,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,

    /// Command to evaluate inside each `git archive` snapshot.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, value_name = "COMMAND")]
    pub command: Vec<String>,
}

fn build_bisect_change_next_pointers(report: &BisectChangeReport) -> Vec<String> {
    if let Some(ref commit) = report.first_bad_commit {
        vec![
            format!("git show {}", commit.short_sha),
            "rewind why-failed".to_string(),
            "rewind check-history".to_string(),
        ]
    } else {
        vec![
            "rewind check-history".to_string(),
            "rewind why-failed".to_string(),
        ]
    }
}

fn write_bisect_change_output(
    report: &BisectChangeReport,
    next: &[String],
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json_mode {
        return write_json_report(report, next, out);
    }
    let mut o = Out::new(out);
    o.line(format_args!(
        "bisect-change: range={}..{} commits={} tested={}",
        report.good_rev, report.bad_rev, report.total_commits_in_range, report.commits_tested
    ))?;
    if let Some(ref c) = report.first_bad_commit {
        o.line(format_args!(
            "first bad commit: {} ({}) {}",
            c.short_sha, c.author, c.subject
        ))?;
        if !c.files_changed.is_empty() {
            o.line(format_args!(
                "files changed: {}",
                c.files_changed.join(", ")
            ))?;
        }
    }
    if let Some(ref g) = report.last_good_commit {
        o.line(format_args!(
            "last good commit: {} {}",
            g.short_sha, g.subject
        ))?;
    }
    o.line(format_args!("summary: {}", report.summary))?;
    o.finish(next)
}

/// CLI handler for `rewind bisect-change`.
pub fn handle_bisect_change(args: &BisectChangeArgs) -> Result<i32> {
    let cfg = BisectChangeConfig {
        repo_dir: args.dir.clone(),
        good_rev: args.good.clone(),
        bad_rev: args.bad.clone(),
        command: args.command.clone(),
    };
    let report = bisect_change(&cfg)?;
    let next = build_bisect_change_next_pointers(&report);
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_bisect_change_output(&report, &next, args.json, &mut out)?;
    Ok(if report.first_bad_commit.is_some() {
        1
    } else {
        0
    })
}

// ---------------------------------------------------------------------------
// 12. check-history
// ---------------------------------------------------------------------------

/// CLI arguments for `rewind check-history`.
#[derive(Clone, Debug, Args)]
pub struct CheckHistoryArgs {
    /// Git repository / Gradle project directory.
    #[arg(long, default_value = ".", value_name = "PATH")]
    pub dir: PathBuf,

    /// Ending revision to walk backwards from.
    #[arg(long, default_value = "HEAD", value_name = "REV")]
    pub rev: String,

    /// Number of commits to check sequentially.
    #[arg(long, default_value_t = 5, value_name = "N")]
    pub commits: usize,

    /// Specific output paths to compare between incremental and clean builds.
    #[arg(long = "output-path", value_name = "PATH")]
    pub output_path: Vec<String>,

    /// Extra Gradle CLI arguments.
    #[arg(long = "gradle-arg", value_name = "ARG")]
    pub gradle_arg: Vec<String>,

    /// Maximum entry diffs per artifact comparison.
    #[arg(long, default_value_t = 64, value_name = "N")]
    pub max_entries: usize,

    /// NOT SUPPORTED by check-history (rejected with exit 2): this command has no VM
    /// execution path. Use `rewind audit-relocatability --vm-matrix` for the cross-OS matrix.
    #[arg(long)]
    pub vm_matrix: bool,

    /// NOT SUPPORTED by check-history (rejected with exit 2); see
    /// `rewind audit-relocatability --vm-matrix --criu-vm <NAME>`.
    #[arg(long, value_name = "NAME")]
    pub criu_vm: Option<String>,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,

    /// Gradle tasks to check across commits (defaults to `build`).
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, value_name = "TASKS")]
    pub tasks: Vec<String>,
}

fn build_check_history_next_pointers(report: &CheckHistoryReport) -> Vec<String> {
    if report.passed {
        vec!["rewind verify-cache".to_string(), "rewind ls".to_string()]
    } else {
        vec![
            "rewind bisect-change".to_string(),
            "rewind verify-cache".to_string(),
            "rewind why-failed".to_string(),
        ]
    }
}

fn write_check_history_output(
    report: &CheckHistoryReport,
    next: &[String],
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json_mode {
        return write_json_report(report, next, out);
    }
    let mut o = Out::new(out);
    o.line(format_args!(
        "check-history: passed={} rev={} commits_checked={} divergences={}",
        report.passed, report.rev, report.commits_checked, report.divergence_count
    ))?;
    for s in &report.steps {
        let cats = if s.diff_categories.is_empty() {
            String::new()
        } else {
            format!(" categories=[{}]", format_categories(&s.diff_categories))
        };
        o.line(format_args!(
            "  {} {} incremental_exit={} clean_exit={} identical={} diverged={}{}",
            s.commit.short_sha,
            s.commit.subject,
            s.incremental_exit_code,
            s.clean_exit_code,
            s.outputs_identical,
            s.diverged,
            cats
        ))?;
        if s.diverged || !s.diff_summary.is_empty() {
            o.line(format_args!("    diff: {}", s.diff_summary))?;
        }
    }
    if let Some(ref c) = report.first_divergent_commit {
        o.line(format_args!(
            "first divergent commit: {} ({}) {}",
            c.short_sha, c.author, c.subject
        ))?;
    }
    o.line(format_args!("summary: {}", report.summary))?;
    o.finish(next)
}

/// CLI handler for `rewind check-history`.
pub fn handle_check_history(args: &CheckHistoryArgs) -> Result<i32> {
    if let Some(msg) =
        unsupported_vm_flags_error("check-history", args.vm_matrix, args.criu_vm.as_deref())
    {
        eprintln!("{msg}");
        return Ok(2);
    }
    let cfg = CheckHistoryConfig {
        repo_dir: args.dir.clone(),
        rev: args.rev.clone(),
        commits: args.commits,
        tasks: default_tasks(&args.tasks),
        output_paths: args.output_path.clone(),
        gradle_args: args.gradle_arg.clone(),
        max_diff_entries: args.max_entries,
    };
    let report = check_history(&cfg)?;
    let next = build_check_history_next_pointers(&report);
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_check_history_output(&report, &next, args.json, &mut out)?;
    Ok(if report.passed { 0 } else { 1 })
}

// ---------------------------------------------------------------------------
// 13. audit-build-syscalls
// ---------------------------------------------------------------------------

/// CLI arguments for `rewind audit-build-syscalls`.
#[derive(Clone, Debug, Args)]
pub struct AuditBuildSyscallsArgs {
    /// Gradle project directory.
    #[arg(long, default_value = ".", value_name = "PATH")]
    pub dir: PathBuf,

    /// Optional `cache-fingerprints.json` or `task-io-manifest.json` path.
    #[arg(long, value_name = "PATH")]
    pub fingerprints: Option<PathBuf>,

    /// Pre-recorded `strace` / `dtruss` / JSON syscall log file for offline auditing.
    #[arg(long, value_name = "PATH")]
    pub syscall_log: Option<PathBuf>,

    /// Execute traced build inside a bridged Linux VM on macOS.
    #[arg(long)]
    pub vm: bool,

    /// Lima/VM instance name for `--vm`.
    #[arg(long, value_name = "NAME")]
    pub criu_vm: Option<String>,

    /// Extra Gradle CLI arguments.
    #[arg(long = "gradle-arg", value_name = "ARG")]
    pub gradle_arg: Vec<String>,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,

    /// Gradle tasks to trace when `--syscall-log` is omitted.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, value_name = "TASKS")]
    pub tasks: Vec<String>,
}

fn build_audit_build_syscalls_next_pointers(report: &AuditBuildSyscallsReport) -> Vec<String> {
    if report.passed {
        vec![
            "rewind verify-cache".to_string(),
            "rewind ls".to_string(),
        ]
    } else {
        vec![
            "rewind verify-inputs --vm".to_string(),
            "rewind suggest-task-annotations".to_string(),
            "rewind verify-cache".to_string(),
        ]
    }
}

fn write_audit_build_syscalls_findings<W: Write>(
    out: &mut Out<'_, W>,
    label: &str,
    findings: &[BuildSyscallFinding],
) -> Result<()> {
    for f in findings {
        out.line(format_args!("  {label} [{:?}]: {}", f.op, f.path))?;
        out.line(format_args!("    fix: {}", f.suggested_fix))?;
    }
    Ok(())
}

fn write_audit_build_syscalls_output(
    report: &AuditBuildSyscallsReport,
    next: &[String],
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json_mode {
        return write_json_report(report, next, out);
    }
    let mut o = Out::new(out);
    o.line(format_args!(
        "audit-build-syscalls: passed={} syscalls={} undeclared_reads={} undeclared_writes={} tracer={} manifest={}",
        report.passed,
        report.total_syscalls_parsed,
        report.undeclared_reads.len(),
        report.undeclared_writes.len(),
        report.tracer_mode,
        report.manifest_source
    ))?;
    write_audit_build_syscalls_findings(&mut o, "undeclared_read", &report.undeclared_reads)?;
    write_audit_build_syscalls_findings(&mut o, "undeclared_write", &report.undeclared_writes)?;
    o.line(format_args!("summary: {}", report.summary))?;
    o.finish(next)
}

/// CLI handler for `rewind audit-build-syscalls`.
pub fn handle_audit_build_syscalls(args: &AuditBuildSyscallsArgs) -> Result<i32> {
    let cfg = AuditBuildSyscallsConfig {
        project_dir: args.dir.clone(),
        tasks: args.tasks.clone(),
        fingerprints_path: args.fingerprints.clone(),
        syscall_log: args.syscall_log.clone(),
        use_vm: args.vm,
        criu_vm: args.criu_vm.clone(),
        gradle_args: args.gradle_arg.clone(),
    };
    let report = audit_build_syscalls(&cfg)?;
    let next = build_audit_build_syscalls_next_pointers(&report);
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_audit_build_syscalls_output(&report, &next, args.json, &mut out)?;
    Ok(if report.passed { 0 } else { 1 })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rewind_core::artifact_diff::crc32_ieee;
    use serde_json::Value;
    use std::fs;
    use tempfile::tempdir;

    fn build_test_jar(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for (name, data) in entries {
            let local_offset = out.len() as u32;
            let crc = crc32_ieee(data);
            let name_bytes = name.as_bytes();
            let size = data.len() as u32;

            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0x0800u16.to_le_bytes());
            out.extend_from_slice(&0x5821u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(data);

            cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0x0800u16.to_le_bytes());
            cd.extend_from_slice(&0x5821u16.to_le_bytes());
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&size.to_le_bytes());
            cd.extend_from_slice(&size.to_le_bytes());
            cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&local_offset.to_le_bytes());
            cd.extend_from_slice(name_bytes);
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
    fn handle_why_failed_emits_report_and_next_pointers() {
        let dir = tempdir().unwrap();
        let report_dir = dir.path().join("build/reports/rewind");
        fs::create_dir_all(&report_dir).unwrap();
        fs::write(
            report_dir.join("failure-report.json"),
            r#"{
                "status": "failed",
                "failedTasks": [":compileJava"],
                "failures": [{
                    "taskPath": ":compileJava",
                    "message": "java.lang.NoSuchMethodError: com.acme.Api.hello()V"
                }]
            }"#,
        )
        .unwrap();

        let args = WhyFailedArgs {
            dir: dir.path().to_path_buf(),
            log: None,
            bytecode_lint: false,
            json: false,
        };
        assert_eq!(handle_why_failed(&args).unwrap(), 0);

        let full =
            analyze_why_failed_with_options(dir.path(), None, &WhyFailedOptions::default())
                .unwrap();
        let next = build_why_failed_next_pointers(&full.report, &full.failure_causes, None);
        // No evidence-free generic pointers: the reports name only a failed task, so the next
        // step is to capture the console log of that task and analyse it.
        for bare in [
            "rewind bisect-tasks",
            "rewind audit-classpath",
            "rewind suggest-task-annotations",
        ] {
            assert!(!next.iter().any(|c| c == bare), "bare pointer {bare}: {next:?}");
        }
        assert!(
            next.iter()
                .any(|c| c.contains("./gradlew -I ") && c.ends_with(":compileJava 2>&1 | tee build.log")),
            "{next:?}"
        );
        assert!(
            next.iter()
                .any(|c| c.starts_with("rewind why-failed --dir ") && c.contains("--log ")),
            "{next:?}"
        );

        let mut text_buf = Vec::new();
        write_why_failed_output(&full, &next, false, &mut text_buf).unwrap();
        let text = String::from_utf8(text_buf).unwrap();
        assert!(text.contains("why-failed: status=failed"));
        assert!(text.contains(":compileJava"));
        assert!(!text.contains("bytecode lint"));

        let mut json_buf = Vec::new();
        write_why_failed_output(&full, &next, true, &mut json_buf).unwrap();
        let parsed: Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(parsed["status"], "failed");
        assert!(!parsed["next"].as_array().unwrap().is_empty());
        assert!(parsed.get("concurrencyFindings").is_none());
    }

    #[test]
    fn why_failed_healthy_project_points_at_failure_capture_only() {
        let dir = tempdir().unwrap();
        let full =
            analyze_why_failed_with_options(dir.path(), None, &WhyFailedOptions::default())
                .unwrap();
        assert_eq!(full.report.status, "no_failures_found");
        let next = build_why_failed_next_pointers(&full.report, &full.failure_causes, None);
        assert!(
            next.iter()
                .any(|c| c.contains("./gradlew -I ")
                    && c.contains("rewind-diagnose-init.gradle.kts")
                    && c.ends_with(" build 2>&1 | tee build.log")),
            "{next:?}"
        );
        assert!(next.iter().all(|c| !c.starts_with("rewind bisect-tasks")
            && !c.starts_with("rewind audit-classpath")
            && !c.starts_with("rewind suggest-task-annotations")
            && !c.starts_with("rewind audit-bytecode")));

        let mut text_buf = Vec::new();
        write_why_failed_output(&full, &next, false, &mut text_buf).unwrap();
        let text = String::from_utf8(text_buf).unwrap();
        assert!(text.contains("no failure evidence"), "{text}");

        // Opt-in lint output goes to its own section/arrays and keeps status.
        let mut linted = full.clone();
        linted.bytecode_lint_ran = true;
        let mut json_buf = Vec::new();
        write_why_failed_output(&linted, &next, true, &mut json_buf).unwrap();
        let parsed: Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(parsed["status"], "no_failures_found");
        assert!(parsed["concurrencyFindings"].as_array().unwrap().is_empty());
        assert!(parsed["gradleStaticFindings"].as_array().unwrap().is_empty());
        let mut text_buf = Vec::new();
        write_why_failed_output(&linted, &next, false, &mut text_buf).unwrap();
        let text = String::from_utf8(text_buf).unwrap();
        assert!(text.contains("bytecode lint (0 findings"), "{text}");
    }

    #[test]
    fn why_failed_pointers_follow_evidence_and_are_complete_commands() {
        use rewind_core::why_failed::{CausalStep, MissingProducerHint};
        let report = WhyFailedReport {
            project_dir: "/w/app".to_string(),
            status: "failed".to_string(),
            reports_read: vec!["failure-report.json".into(), "hermeticity-report.json".into()],
            failed_tasks: vec![":b:use".to_string()],
            first_changed_task: Some(":a:gen".to_string()),
            upstream_causal_chain: vec![CausalStep {
                task_path: ":a:gen".into(),
                order_index: 0,
                outcome: "EXECUTED".into(),
                changed: true,
                is_first_changed: true,
                failed: false,
                change_reasons: vec!["undeclared output: build/gen/x".into()],
                execution_reasons: vec![],
            }],
            missing_producers: vec![MissingProducerHint {
                consumer_task: ":b:use".into(),
                missing_resource: "a/build/gen/x".into(),
                missing_kind: "file".into(),
                producer_task: Some(":a:gen".into()),
                evidence: "e".into(),
                depends_on_fix: None,
                groovy_fix: None,
                producer_candidates: vec![],
                ambiguous: false,
            }],
            signatures: vec![],
            summary: "Failed tasks: :b:use".into(),
        };
        let next = build_why_failed_next_pointers(&report, &[], Some(Path::new("build.log")));
        assert_eq!(
            next,
            vec![
                "rewind check-build --dir /w/app --seeds 10 -- :a:gen :b:use".to_string(),
                "rewind bisect-tasks --dir /w/app --seeds 10 -- :a:gen :b:use".to_string(),
                "rewind suggest-task-annotations --dir /w/app".to_string(),
            ]
        );
    }

    #[test]
    fn why_failed_pointers_act_on_the_root_cause_kind() {
        let cause =|task: Option<&str>, kind: &str, root: &str| FailureCause {
            task_path: task.map(str::to_string),
            root_cause: Some(root.to_string()),
            kind: kind.to_string(),
            where_location: None,
            compiler_errors: vec![],
        };
        let report = WhyFailedReport {
            project_dir: "/w/app".to_string(),
            status: "failed".to_string(),
            reports_read: vec![],
            failed_tasks: vec![":compileJava".into(), ":compileTestJava".into(), ":lib:compileJava".into()],
            first_changed_task: None,
            upstream_causal_chain: vec![],
            missing_producers: vec![],
            signatures: vec![],
            summary: String::new(),
        };
        let causes = vec![
                cause(Some(":compileJava"), "compilation", "/w/app/A.java:3: cannot find symbol"),
                cause(Some(":compileTestJava"), "dependency_not_found", "Could not find org.hamcrest:hamcrest:99.9."),
                cause(
                    Some(":lib:compileJava"),
                    "worker_crash",
                    "Gradle Worker Daemon 1 of :lib:compileJava was terminated by SIGTERM (exit 143) after 910 s",
                ),
                cause(None, "script_evaluation", "Could not get unknown property 'x'"),
        ];
        let next = build_why_failed_next_pointers(&report, &causes, Some(Path::new("build.log")));
        assert_eq!(
            next,
            vec![
                "cd /w/app && ./gradlew :compileJava".to_string(),
                "cd /w/app && ./gradlew dependencyInsight --configuration testCompileClasspath --dependency org.hamcrest:hamcrest".to_string(),
                "cd /w/app && ./gradlew :lib:compileJava --info".to_string(),
                "cd /w/app && ./gradlew help --stacktrace".to_string(),
            ]
        );
        assert!(next.iter().all(|c| !c.contains("check-build")));
    }

    #[test]
    fn handle_audit_classpath_detects_duplicates_and_missing_class_exit_code() {
        let dir = tempdir().unwrap();
        let jar_a = dir.path().join("a.jar");
        let jar_b = dir.path().join("b.jar");
        fs::write(&jar_a, build_test_jar(&[("com/acme/Svc.class", b"v1")])).unwrap();
        fs::write(&jar_b, build_test_jar(&[("com/acme/Svc.class", b"v2")])).unwrap();

        let cp = std::env::join_paths([&jar_a, &jar_b])
            .unwrap()
            .to_string_lossy()
            .into_owned();

        let mut ok_args = audit_args(Some(cp.clone()), None);
        ok_args.symbol = vec!["com.acme.Svc".to_string()];
        assert_eq!(handle_audit_classpath(&ok_args).unwrap(), 0);

        let mut miss_args = audit_args(Some(cp), None);
        miss_args.symbol = vec!["com.acme.DoesNotExist".to_string()];
        assert_eq!(handle_audit_classpath(&miss_args).unwrap(), 1);

        let (report, next) = run_audit_classpath(&miss_args).unwrap();
        assert_eq!(report.duplicates.len(), 1);
        assert!(report.duplicates[0].bytes_differ);
        // An absent class says nothing about the byte-different Svc copies: no unrelated pointers.
        assert!(next.is_empty(), "{next:?}");
        let text = audit_text(&report, &next, true);
        assert!(text.contains("duplicate [class] com/acme/Svc.class bytes_differ=true"));
        assert!(text.contains("shadowed:"));
        assert!(text.contains("differing duplicates"));
        assert!(!text.contains("why-failed") && !text.contains("check-build"));
        assert!(!audit_text(&report, &next, false).contains("duplicate [class]"));
    }

    fn audit_args(cp: Option<String>, dir: Option<PathBuf>) -> AuditClasspathArgs {
        AuditClasspathArgs {
            cp,
            dir,
            symbol: Vec::new(),
            error: Vec::new(),
            include_metadata: false,
            allow_missing: false,
            list_duplicates: false,
            json: false,
        }
    }

    fn audit_text(report: &ClasspathAuditReport, next: &[String], list: bool) -> String {
        let mut buf = Vec::new();
        write_audit_classpath_output(report, next, false, list, &mut buf).unwrap();
        String::from_utf8(buf).unwrap()
    }

    /// Minimal valid `.class` (Java 17) declaring `methods` as `public void m()`.
    fn tiny_class(name: &str, methods: &[&str]) -> Vec<u8> {
        let mut cp: Vec<u8> = Vec::new();
        let utf8 = |cp: &mut Vec<u8>, s: &str| {
            cp.push(1);
            cp.extend_from_slice(&(s.len() as u16).to_be_bytes());
            cp.extend_from_slice(s.as_bytes());
        };
        // #1 name, #2 Class(#1), #3 java/lang/Object, #4 Class(#3), #5 "()V", #6.. method names
        utf8(&mut cp, name);
        cp.extend_from_slice(&[7, 0, 1]);
        utf8(&mut cp, "java/lang/Object");
        cp.extend_from_slice(&[7, 0, 3]);
        utf8(&mut cp, "()V");
        for m in methods {
            utf8(&mut cp, m);
        }
        let mut out = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 61];
        out.extend_from_slice(&(6 + methods.len() as u16).to_be_bytes());
        out.extend_from_slice(&cp);
        out.extend_from_slice(&[0x00, 0x21, 0, 2, 0, 4, 0, 0, 0, 0]); // flags, this, super, ifaces, fields
        out.extend_from_slice(&(methods.len() as u16).to_be_bytes());
        for i in 0..methods.len() as u16 {
            out.extend_from_slice(&[0, 1]);
            out.extend_from_slice(&(6 + i).to_be_bytes());
            out.extend_from_slice(&[0, 5, 0, 0]);
        }
        out.extend_from_slice(&[0, 0]);
        out
    }

    #[test]
    fn audit_classpath_all_missing_entries_is_unusable_exit_2() {
        let cp = std::env::join_paths(["/nonexistent/rewind/a.jar", "/nonexistent/rewind/b.jar"])
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let mut args = audit_args(Some(cp), None);
        assert_eq!(handle_audit_classpath(&args).unwrap(), 2);
        args.allow_missing = true;
        assert_eq!(handle_audit_classpath(&args).unwrap(), 2);

        let (report, next) = run_audit_classpath(&args).unwrap();
        assert!(next.is_empty());
        let text = audit_text(&report, &next, false);
        assert!(text.contains("verdict=unusable"), "{text}");
        assert!(text.contains("missing [0] /nonexistent/rewind/a.jar"));
        assert!(text.contains("missing [1] /nonexistent/rewind/b.jar"));
        assert!(text.contains("error: no readable classpath entry"));
        let mut json = Vec::new();
        write_audit_classpath_output(&report, &next, true, false, &mut json).unwrap();
        let json: Value = serde_json::from_slice(&json).unwrap();
        assert_eq!(json["verdict"], "unusable");
        assert_eq!(json["missingEntries"], 2);
        assert_eq!(json["readableEntries"], 0);
    }

    #[test]
    fn audit_classpath_missing_entry_is_incomplete_unless_allow_missing() {
        let dir = tempdir().unwrap();
        let jar = dir.path().join("a.jar");
        fs::write(&jar, build_test_jar(&[("com/acme/Svc.class", b"v1")])).unwrap();
        let missing = dir.path().join("build/classes/java/main");
        let cp = std::env::join_paths([&jar, &missing])
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let mut args = audit_args(Some(cp), None);
        assert_eq!(handle_audit_classpath(&args).unwrap(), 2);
        let (report, next) = run_audit_classpath(&args).unwrap();
        let text = audit_text(&report, &next, false);
        assert!(text.contains("verdict=incomplete"), "{text}");
        assert!(text.contains("INCOMPLETE: 1 of 2 entries were not scanned"));
        assert!(text.contains("--allow-missing"));

        args.allow_missing = true;
        assert_eq!(handle_audit_classpath(&args).unwrap(), 0);
        let (report, next) = run_audit_classpath(&args).unwrap();
        assert!(report.incomplete);
        assert!(audit_text(&report, &next, false).contains("partial audit accepted"));
    }

    #[test]
    fn audit_classpath_prints_resolution_first_and_aggregates_conflicting_pairs() {
        let dir = tempdir().unwrap();
        let old = dir.path().join("api-1.0.jar");
        let new = dir.path().join("api-2.0.jar");
        let mut old_entries: Vec<(String, Vec<u8>)> =
            vec![("com/acme/Api.class".into(), tiny_class("com/acme/Api", &["a"]))];
        let mut new_entries: Vec<(String, Vec<u8>)> =
            vec![("com/acme/Api.class".into(), tiny_class("com/acme/Api", &["a", "b"]))];
        for i in 0..20 {
            let name = format!("com/acme/C{i}");
            old_entries.push((format!("{name}.class"), tiny_class(&name, &["x"])));
            new_entries.push((format!("{name}.class"), tiny_class(&name, &["x", "y"])));
        }
        let as_refs = |v: &[(String, Vec<u8>)]| -> Vec<u8> {
            let refs: Vec<(&str, &[u8])> =
                v.iter().map(|(n, d)| (n.as_str(), d.as_slice())).collect();
            build_test_jar(&refs)
        };
        fs::write(&old, as_refs(&old_entries)).unwrap();
        fs::write(&new, as_refs(&new_entries)).unwrap();
        let cp = std::env::join_paths([&old, &new])
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let mut args = audit_args(Some(cp), None);
        args.error = vec!["java.lang.NoSuchMethodError: 'void com.acme.Api.b()'".to_string()];
        assert_eq!(handle_audit_classpath(&args).unwrap(), 1);

        let (report, next) = run_audit_classpath(&args).unwrap();
        assert_eq!(report.conflicting_duplicates, 21);
        assert_eq!(report.duplicate_pairs.len(), 1);
        assert_eq!(report.duplicate_pairs[0].abi_differ, 21);
        let text = audit_text(&report, &next, false);
        let res_at = text.find("resolution: ").expect(&text);
        let dup_at = text.find("conflicting duplicates").expect(&text);
        assert!(res_at < dup_at, "{text}");
        assert!(text.contains("Shadowing conflict"));
        assert!(text.contains("21 of 21 duplicate classes differ in members"));
        assert!(text.contains("first 5 of 21:"));
        assert!(!text.contains("duplicate [class]"));
        assert!(text.lines().count() <= 16, "{text}");
        assert!(text.contains("fix: 'api-1.0.jar' wins and lacks com.acme.Api.b"));
        assert!(text.contains("put 'api-2.0.jar' before 'api-1.0.jar'"));
        assert_eq!(next.len(), 1, "{next:?}");
        assert!(next[0].starts_with("rewind diff-artifacts "));

        // In a Gradle project the standard fix and dependencyInsight are named.
        fs::write(dir.path().join("build.gradle"), "").unwrap();
        args.dir = Some(dir.path().to_path_buf());
        let (report, next) = run_audit_classpath(&args).unwrap();
        assert!(next.contains(
            &"./gradlew dependencyInsight --dependency api --configuration runtimeClasspath"
                .to_string()
        ));
        assert!(report.fix_hints.iter().any(|h| h.starts_with("Gradle: ")));
    }

    #[test]
    fn audit_classpath_dir_identical_duplicates_are_clean_and_source_is_stated() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("build.gradle"), "").unwrap();
        let classes = dir.path().join("build/classes/java/main");
        fs::create_dir_all(classes.join("com/acme")).unwrap();
        let cls = tiny_class("com/acme/Api", &["a"]);
        fs::write(classes.join("com/acme/Api.class"), &cls).unwrap();
        fs::create_dir_all(dir.path().join("build/libs")).unwrap();
        fs::write(
            dir.path().join("build/libs/app-1.0.jar"),
            build_test_jar(&[("com/acme/Api.class", &cls)]),
        )
        .unwrap();
        let args = audit_args(None, Some(dir.path().to_path_buf()));
        assert_eq!(handle_audit_classpath(&args).unwrap(), 0);
        let (report, next) = run_audit_classpath(&args).unwrap();
        assert!(next.is_empty(), "{next:?}");
        assert_eq!(report.identical_duplicates, 1);
        assert_eq!(report.conflicting_duplicates, 0);
        let text = audit_text(&report, &next, false);
        assert!(text.contains("verdict=clean"), "{text}");
        assert!(text.contains("heuristic discovery from build output directories"));
        assert!(text.contains("not the resolved runtime classpath"));
        assert!(text.contains("[0] ") && text.contains("[1] "));
        assert!(text.contains("identical duplicates (same bytes; not a linkage conflict):"));
        assert!(!text.contains("conflicting duplicates"));
        assert!(!text.contains("next:"));
    }

    #[test]
    fn handle_audit_classpath_respects_include_metadata_flag() {
        let dir = tempdir().unwrap();
        let jar_a = dir.path().join("a.jar");
        let jar_b = dir.path().join("b.jar");
        fs::write(
            &jar_a,
            build_test_jar(&[
                ("module-info.class", b"mod-a"),
                ("META-INF/LICENSE.txt", b"lic-a"),
                ("COPYRIGHT.txt", b"copy-a"),
                ("com/acme/Svc.class", b"v1"),
            ]),
        )
        .unwrap();
        fs::write(
            &jar_b,
            build_test_jar(&[
                ("module-info.class", b"mod-b"),
                ("META-INF/LICENSE.txt", b"lic-b"),
                ("COPYRIGHT.txt", b"copy-b"),
                ("com/acme/Svc.class", b"v2"),
            ]),
        )
        .unwrap();

        let cp = std::env::join_paths([&jar_a, &jar_b])
            .unwrap()
            .to_string_lossy()
            .into_owned();

        let mut default_args = audit_args(Some(cp.clone()), None);
        default_args.json = true;
        let mut default_buf = Vec::new();
        let (default_report, default_next) = run_audit_classpath(&default_args).unwrap();
        write_audit_classpath_output(&default_report, &default_next, true, false, &mut default_buf)
            .unwrap();
        let default_json: serde_json::Value = serde_json::from_slice(&default_buf).unwrap();
        assert_eq!(default_json["duplicates"].as_array().unwrap().len(), 1);
        assert_eq!(default_json["duplicatePairs"].as_array().unwrap().len(), 1);
        assert_eq!(default_json["classpathSource"]["kind"], "explicit");

        let mut include_args = audit_args(Some(cp), None);
        include_args.include_metadata = true;
        include_args.json = true;
        assert_eq!(handle_audit_classpath(&include_args).unwrap(), 0);
        let (include_report, include_next) = run_audit_classpath(&include_args).unwrap();
        let mut include_buf = Vec::new();
        write_audit_classpath_output(&include_report, &include_next, true, false, &mut include_buf)
            .unwrap();
        let include_json: serde_json::Value = serde_json::from_slice(&include_buf).unwrap();
        assert_eq!(include_json["duplicates"].as_array().unwrap().len(), 4);
    }

    #[test]
    fn handle_diff_build_inputs_reports_changes_and_abs_leaks() {
        let dir = tempdir().unwrap();
        let baseline = dir.path().join("prev.json");
        let current = dir.path().join("curr.json");

        fs::write(
            &baseline,
            r#"{
                "tasks": [{
                    "taskPath": ":compileJava",
                    "hasActions": true,
                    "outcome": "EXECUTED",
                    "inputProperties": {"target": "17"},
                    "inputFiles": {
                        "src/Main.java": {"size": 10, "mtimeMillis": 100, "sha256": "aaa"}
                    },
                    "dependencyHashes": {"com.acme:lib:1.0": "111"},
                    "absolutePathLeaks": []
                }]
            }"#,
        )
        .unwrap();
        fs::write(
            &current,
            r#"{
                "tasks": [{
                    "taskPath": ":compileJava",
                    "hasActions": true,
                    "outcome": "EXECUTED",
                    "inputProperties": {"target": "21"},
                    "inputFiles": {
                        "src/Main.java": {"size": 12, "mtimeMillis": 200, "sha256": "bbb"}
                    },
                    "dependencyHashes": {"com.acme:lib:1.0": "222"},
                    "absolutePathLeaks": [{
                        "propertyKey": "genDir",
                        "matchedKind": "unix_home_path",
                        "value": "/Users/dev/out"
                    }]
                }]
            }"#,
        )
        .unwrap();

        let args = DiffBuildInputsArgs {
            dir: dir.path().to_path_buf(),
            baseline: Some(baseline.clone()),
            current: Some(current.clone()),
            json: false,
        };
        assert_eq!(handle_diff_build_inputs(&args).unwrap(), 0);

        let report =
            diff_build_inputs(dir.path(), Some(&baseline), Some(&current)).unwrap();
        assert_eq!(report.tasks_with_changes, 1);
        assert_eq!(report.absolute_path_leaks_count, 1);
        let next = build_diff_build_inputs_next_pointers(&report);

        let mut text_buf = Vec::new();
        write_diff_build_inputs_output(&report, &next, false, &mut text_buf).unwrap();
        let text = String::from_utf8(text_buf).unwrap();
        assert!(text.contains("diff-build-inputs: total_tasks=1 changed=1"));
        assert!(text.contains("file [content_changed]: src/Main.java"));
        assert!(text.contains("prop [changed]: target"));
        assert!(text.contains("dep [changed]: com.acme:lib:1.0"));
        assert!(text.contains("abs_path_leak [unix_home_path]: genDir=/Users/dev/out"));
        assert!(text.contains("next: rewind suggest-task-annotations"));

        let mut json_buf = Vec::new();
        write_diff_build_inputs_output(&report, &next, true, &mut json_buf).unwrap();
        let parsed: Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(parsed["tasksWithChanges"], 1);
        assert!(!parsed["next"].as_array().unwrap().is_empty());
    }

    #[test]
    fn handle_suggest_task_annotations_emits_kotlin_and_groovy_snippets() {
        let dir = tempdir().unwrap();
        let fp_path = dir.path().join("cache-fingerprints.json");
        fs::write(
            &fp_path,
            r#"{
                "tasks": [{
                    "taskPath": ":generateConfig",
                    "hasActions": true,
                    "outcome": "EXECUTED",
                    "inputProperties": {"outDir": "/Users/dev/project/build/gen"},
                    "inputFiles": {},
                    "dependencyHashes": {},
                    "absolutePathLeaks": [{
                        "propertyKey": "outDir",
                        "matchedKind": "unix_home_path",
                        "value": "/Users/dev/project/build/gen"
                    }]
                }]
            }"#,
        )
        .unwrap();

        let args = SuggestTaskAnnotationsArgs {
            dir: dir.path().to_path_buf(),
            hermeticity: None,
            fingerprints: Some(fp_path.clone()),
            json: false,
        };
        assert_eq!(handle_suggest_task_annotations(&args).unwrap(), 0);

        let report = suggest_task_annotations(dir.path(), None, Some(&fp_path)).unwrap();
        assert!(report.total_suggestions >= 1);
        let next = build_suggest_task_annotations_next_pointers();

        let mut text_buf = Vec::new();
        write_suggest_task_annotations_output(&report, &next, false, &mut text_buf).unwrap();
        let text = String::from_utf8(text_buf).unwrap();
        assert!(text.contains("suggest-task-annotations: total="));
        assert!(text.contains("kotlin:"));
        assert!(text.contains("groovy:"));
        assert!(text.contains("@PathSensitive(PathSensitivity.RELATIVE)"));
        assert!(text.contains("next: rewind verify-inputs"));

        let mut json_buf = Vec::new();
        write_suggest_task_annotations_output(&report, &next, true, &mut json_buf).unwrap();
        let parsed: Value = serde_json::from_slice(&json_buf).unwrap();
        assert!(parsed["totalSuggestions"].as_u64().unwrap() >= 1);
        assert!(!parsed["next"].as_array().unwrap().is_empty());
    }

    #[test]
    fn build_why_failed_next_pointers_emits_bisect_order_on_state_leak_signals() {
        use rewind_core::log_signatures::{LogSignatureMatch, SignatureCategory};

        let sig_report = WhyFailedReport {
            project_dir: ".".to_string(),
            status: "failed".to_string(),
            reports_read: Vec::new(),
            failed_tasks: vec![":test".to_string()],
            first_changed_task: None,
            upstream_causal_chain: Vec::new(),
            missing_producers: Vec::new(),
            signatures: vec![LogSignatureMatch {
                id: "order_dependent_state_leak".to_string(),
                category: SignatureCategory::Code,
                label: "Order-dependent state leak".to_string(),
                matched_text: "state leak".to_string(),
                remediation: "Run bisect-order".to_string(),
                next_commands: Vec::new(),
                source: "build.log".to_string(),
            }],
            summary: "Task :test failed".to_string(),
        };
        let sig_next = build_why_failed_next_pointers(&sig_report, &[], None);
        assert!(sig_next.contains(&"rewind bisect-order".to_string()));

        let summary_report = WhyFailedReport {
            project_dir: ".".to_string(),
            status: "failed".to_string(),
            reports_read: Vec::new(),
            failed_tasks: vec![":test".to_string()],
            first_changed_task: None,
            upstream_causal_chain: Vec::new(),
            missing_producers: Vec::new(),
            signatures: Vec::new(),
            summary: "Detected static mutation / state-leak across test execution".to_string(),
        };
        let summary_next = build_why_failed_next_pointers(&summary_report, &[], None);
        assert!(summary_next.contains(&"rewind bisect-order".to_string()));
    }

    #[test]
    fn parse_bisect_tasks_snapshot_flags_and_format_snapshot_stats() {
        use clap::Parser;
        use rewind_core::build_snapshot::BuildSnapshotStats;
        use rewind_core::snapshot::SnapshotMode;

        #[derive(Parser)]
        struct Wrap {
            #[command(flatten)]
            args: BisectTasksArgs,
        }

        let parsed = Wrap::try_parse_from([
            "bisect-tasks",
            "--dir",
            "/tmp/proj",
            "--snapshot-mode",
            "vm",
            "--criu-vm",
            "rewind-linux",
            "--snapshot-threshold-steps",
            "42",
            "--",
            ":compileJava",
            ":test",
        ])
        .unwrap();
        let cfg = parsed.args.snapshot.to_run_config();
        assert_eq!(cfg.mode, SnapshotMode::Vm);
        assert_eq!(cfg.criu_vm.as_deref(), Some("rewind-linux"));
        assert_eq!(cfg.threshold_steps, Some(42));
        assert_eq!(parsed.args.tasks, vec![":compileJava", ":test"]);

        let report = BisectTasksReport {
            status: "found".to_string(),
            passing_order: vec![":a".to_string(), ":b".to_string()],
            failing_order: vec![":b".to_string(), ":a".to_string()],
            interpolation_steps: 1,
            transition_index: Some(0),
            minimal_subset: vec![":a".to_string(), ":b".to_string()],
            critical_pass_order: Vec::new(),
            critical_fail_order: Vec::new(),
            critical_pair: None,
            runs_executed: 3,
            cache_hits: 1,
            truncated_by_budget: false,
            failure_excerpt: None,
            lazy_config_note: "use lazy".to_string(),
            diagnosis: "done".to_string(),
            snapshot_stats: Some(BuildSnapshotStats {
                cow_clones: 4,
                prefix_hits: 2,
                suffix_only_runs: 2,
                full_runs: 1,
                total_clone_ms: 17,
                ..Default::default()
            }),
        };
        let next = build_bisect_tasks_next_pointers(&report);
        let mut buf = Vec::new();
        write_bisect_tasks_output(&report, &next, false, &mut buf).unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert!(text.contains(
            "snapshot_stats: cow_clones=4 prefix_hits=2 suffix_only_runs=2 total_clone_ms=17"
        ));
    }

    #[test]
    fn parse_verify_inputs_vm_flags_and_format_vm_isolation_note() {
        use clap::Parser;

        #[derive(Parser)]
        struct Wrap {
            #[command(flatten)]
            args: VerifyInputsArgs,
        }

        let parsed = Wrap::try_parse_from([
            "verify-inputs",
            "--dir",
            "/tmp/proj",
            "--vm",
            "--vm-offline",
            "--criu-vm",
            "lima-rewind",
            "--",
            ":compileJava",
        ])
        .unwrap();
        assert!(parsed.args.vm);
        assert!(parsed.args.vm_offline);
        assert_eq!(parsed.args.criu_vm.as_deref(), Some("lima-rewind"));
        assert_eq!(parsed.args.task, vec![":compileJava"]);

        let report = VerifyInputsReport {
            task: ":compileJava".to_string(),
            sandbox_mode_requested: SandboxMode::Auto,
            sandbox_mode_used: SandboxMode::Bwrap,
            manifest_source: "cache-fingerprints.json".to_string(),
            declared_inputs: vec!["src/Main.java".to_string()],
            symlinked_inputs: Vec::new(),
            symlinked_scaffolding: Vec::new(),
            passed: true,
            inconclusive: false,
            exit_code: 0,
            missing_inputs: Vec::new(),
            suggested_fixes: Vec::new(),
            stdout_excerpt: String::new(),
            stderr_excerpt: String::new(),
            summary: "ok".to_string(),
            vm_isolation_note: Some("Executed inside read-only VM netns=offline".to_string()),
        };
        let next = build_verify_inputs_next_pointers(&report);
        let mut buf = Vec::new();
        write_verify_inputs_output(&report, &next, false, &mut buf).unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert!(text.contains("vm_isolation_note: Executed inside read-only VM netns=offline"));
    }

    #[test]
    fn parse_audit_relocatability_vm_matrix_flags_and_format_matrix_collisions() {
        use clap::Parser;
        use rewind_core::build_snapshot::{
            CaseSensitivityCollision, MatrixCellOutcome, RelocatabilityMatrixCell,
            VmMatrixRelocatabilityReport,
        };

        #[derive(Parser)]
        struct Wrap {
            #[command(flatten)]
            args: AuditRelocatabilityArgs,
        }

        let parsed = Wrap::try_parse_from([
            "audit-relocatability",
            "--dir",
            "/tmp/proj",
            "--vm-matrix",
            "--criu-vm",
            "lima-ext4",
            "--",
            "assemble",
        ])
        .unwrap();
        assert!(parsed.args.vm_matrix);
        assert_eq!(parsed.args.criu_vm.as_deref(), Some("lima-ext4"));
        assert_eq!(parsed.args.tasks, vec!["assemble"]);

        let report = AuditRelocatabilityReport {
            relocatable: false,
            verdict: CacheRelocationVerdict::NotRelocatable,
            verdict_reason: None,
            compared_outputs: 0,
            embedded_absolute_path: false,
            dir_a: "/tmp/a".to_string(),
            dir_b: "/tmp/b".to_string(),
            exit_code_a: 0,
            exit_code_b: 0,
            diffs: Vec::new(),
            categories: Vec::new(),
            remediations: Vec::new(),
            summary: "matrix mismatch".to_string(),
            vm_matrix_report: Some(VmMatrixRelocatabilityReport {
                relocatable: false,
                embedded_absolute_path: false,
                case_sensitivity_collisions: vec![CaseSensitivityCollision {
                    lower_key: "src/config.properties".to_string(),
                    variants: vec![
                        "src/Config.properties".to_string(),
                        "src/config.properties".to_string(),
                    ],
                }],
                cells: vec![
                    MatrixCellOutcome {
                        cell: RelocatabilityMatrixCell {
                            name: "host-short-utc".to_string(),
                            os_label: "macos".to_string(),
                            fs_case_sensitive: false,
                            tz: "UTC".to_string(),
                            lc_all: "C".to_string(),
                            umask: "022".to_string(),
                            workspace_subpath: "a".to_string(),
                            via_vm: false,
                        },
                        exit_code: 0,
                        workspace_dir: "/tmp/a".to_string(),
                        stdout_excerpt: String::new(),
                        stderr_excerpt: String::new(),
                    },
                    MatrixCellOutcome {
                        cell: RelocatabilityMatrixCell {
                            name: "linux-ext4-tokyo".to_string(),
                            os_label: "linux".to_string(),
                            fs_case_sensitive: true,
                            tz: "Asia/Tokyo".to_string(),
                            lc_all: "tr_TR.UTF-8".to_string(),
                            umask: "002".to_string(),
                            workspace_subpath: "deep/path".to_string(),
                            via_vm: true,
                        },
                        exit_code: 0,
                        workspace_dir: "/tmp/b".to_string(),
                        stdout_excerpt: String::new(),
                        stderr_excerpt: String::new(),
                    },
                ],
                diffs: Vec::new(),
                categories: Vec::new(),
                remediations: Vec::new(),
                summary: "2 cells checked".to_string(),
            }),
        };
        let next = build_audit_relocatability_next_pointers(
            &report,
            Path::new("/tmp/proj"),
            &["assemble".to_string()],
        );
        assert!(next.contains(&"rewind verify-cache --dir /tmp/proj -- assemble".to_string()));
        let mut buf = Vec::new();
        write_audit_relocatability_output(&report, &next, false, &mut buf).unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert!(text.contains("vm_matrix: cells=2 relocatable=false case_collisions=1"));
        assert!(text.contains(
            "case_collision [src/config.properties]: src/Config.properties, src/config.properties"
        ));
    }

    #[test]
    fn parse_and_handle_audit_build_syscalls_offline_fixture() {
        use clap::Parser;

        #[derive(Parser)]
        struct Wrap {
            #[command(flatten)]
            args: AuditBuildSyscallsArgs,
        }

        let dir = tempdir().unwrap();
        let fp_path = dir.path().join("cache-fingerprints.json");
        fs::write(
            &fp_path,
            r#"{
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
            }"#,
        )
        .unwrap();

        let clean_log = dir.path().join("clean.strace");
        fs::write(
            &clean_log,
            format!(
                "101 openat(AT_FDCWD, \"{proj}/src/main/java/App.java\", O_RDONLY) = 3\n\
                 101 openat(AT_FDCWD, \"{proj}/build/classes/App.class\", O_WRONLY|O_CREAT|O_TRUNC, 0644) = 4\n",
                proj = dir.path().display()
            ),
        )
        .unwrap();

        let parsed_clean = Wrap::try_parse_from([
            "audit-build-syscalls",
            "--dir",
            dir.path().to_str().unwrap(),
            "--fingerprints",
            fp_path.to_str().unwrap(),
            "--syscall-log",
            clean_log.to_str().unwrap(),
            "--vm",
            "--criu-vm",
            "lima-strace",
            "--gradle-arg",
            "--info",
            "--",
            ":compileJava",
        ])
        .unwrap();
        assert!(parsed_clean.args.vm);
        assert_eq!(parsed_clean.args.criu_vm.as_deref(), Some("lima-strace"));
        assert_eq!(parsed_clean.args.gradle_arg, vec!["--info"]);
        assert_eq!(parsed_clean.args.tasks, vec![":compileJava"]);
        assert_eq!(handle_audit_build_syscalls(&parsed_clean.args).unwrap(), 0);

        let dirty_log = dir.path().join("dirty.strace");
        fs::write(
            &dirty_log,
            format!(
                "101 openat(AT_FDCWD, \"{proj}/src/main/java/App.java\", O_RDONLY) = 3\n\
                 101 openat(AT_FDCWD, \"{proj}/secret.env\", O_RDONLY) = 4\n\
                 101 openat(AT_FDCWD, \"{proj}/build/untracked.txt\", O_WRONLY|O_CREAT|O_TRUNC, 0644) = 5\n",
                proj = dir.path().display()
            ),
        )
        .unwrap();

        let dirty_args = AuditBuildSyscallsArgs {
            dir: dir.path().to_path_buf(),
            fingerprints: Some(fp_path.clone()),
            syscall_log: Some(dirty_log.clone()),
            vm: false,
            criu_vm: None,
            gradle_arg: Vec::new(),
            json: false,
            tasks: Vec::new(),
        };
        assert_eq!(handle_audit_build_syscalls(&dirty_args).unwrap(), 1);

        let dirty_report = audit_build_syscalls(&AuditBuildSyscallsConfig {
            project_dir: dir.path().to_path_buf(),
            tasks: Vec::new(),
            fingerprints_path: Some(fp_path),
            syscall_log: Some(dirty_log),
            use_vm: false,
            criu_vm: None,
            gradle_args: Vec::new(),
        })
        .unwrap();
        let next = build_audit_build_syscalls_next_pointers(&dirty_report);
        assert!(next.contains(&"rewind verify-inputs --vm".to_string()));
        assert!(next.contains(&"rewind suggest-task-annotations".to_string()));
        assert!(next.contains(&"rewind verify-cache".to_string()));

        let mut text_buf = Vec::new();
        write_audit_build_syscalls_output(&dirty_report, &next, false, &mut text_buf).unwrap();
        let text = String::from_utf8(text_buf).unwrap();
        assert!(text.contains(
            "audit-build-syscalls: passed=false syscalls=3 undeclared_reads=1 undeclared_writes=1"
        ));
        assert!(text.contains("secret.env"));
        assert!(text.contains("build/untracked.txt"));
        assert!(text.contains("fix: Declare input file 'secret.env'"));
        assert!(text.contains("fix: Declare output file 'build/untracked.txt'"));
        assert!(text.contains("next: rewind verify-inputs --vm"));

        let mut json_buf = Vec::new();
        write_audit_build_syscalls_output(&dirty_report, &next, true, &mut json_buf).unwrap();
        let parsed: Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(parsed["passed"], false);
        assert_eq!(parsed["undeclaredReads"].as_array().unwrap().len(), 1);
        assert_eq!(parsed["undeclaredWrites"].as_array().unwrap().len(), 1);
        assert!(!parsed["next"].as_array().unwrap().is_empty());
    }

    /// Mock Gradle project whose wrapper writes one fixed output and never hits the cache.
    #[cfg(unix)]
    fn mock_no_cache_project() -> tempfile::TempDir {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("settings.gradle"), "").unwrap();
        let gradlew = dir.path().join("gradlew");
        fs::write(
            &gradlew,
            "#!/bin/sh\nmkdir -p build/libs; echo fixed > build/libs/app.txt\necho '> Task :jar'\necho BUILD SUCCESSFUL\n",
        )
        .unwrap();
        fs::set_permissions(&gradlew, fs::Permissions::from_mode(0o755)).unwrap();
        dir
    }

    #[test]
    fn vm_flags_are_refused_with_exit_2_where_no_vm_path_exists() {
        use clap::Parser;

        #[derive(Parser)]
        struct Vc {
            #[command(flatten)]
            args: VerifyCacheArgs,
        }
        #[derive(Parser)]
        struct Vn {
            #[command(flatten)]
            args: VerifyNormalizersArgs,
        }
        #[derive(Parser)]
        struct Fi {
            #[command(flatten)]
            args: FuzzInputsArgs,
        }
        #[derive(Parser)]
        struct Ch {
            #[command(flatten)]
            args: CheckHistoryArgs,
        }

        // A directory that does not exist: refusal must happen before any build is attempted.
        let dir = "/nonexistent/rewind-vm-flag-test";
        let vc = Vc::try_parse_from(["x", "--dir", dir, "--vm-matrix", "--criu-vm", "nosuchvm", "--", "build"]).unwrap();
        assert_eq!(handle_verify_cache(&vc.args).unwrap(), 2);
        let vn = Vn::try_parse_from(["x", "--dir", dir, "--criu-vm", "nosuchvm"]).unwrap();
        assert_eq!(handle_verify_normalizers(&vn.args).unwrap(), 2);
        let fi = Fi::try_parse_from(["x", "--dir", dir, "--vm-matrix"]).unwrap();
        assert_eq!(handle_fuzz_inputs(&fi.args).unwrap(), 2);
        let ch = Ch::try_parse_from(["x", "--dir", dir, "--vm-matrix"]).unwrap();
        assert_eq!(handle_check_history(&ch.args).unwrap(), 2);

        let msg = unsupported_vm_flags_error("verify-cache", true, Some("nosuchvm")).unwrap();
        assert!(msg.contains("does not support --vm-matrix"));
        assert!(msg.contains("rewind audit-relocatability --vm-matrix"));
        let msg = unsupported_vm_flags_error("check-history", false, Some("lima")).unwrap();
        assert!(msg.contains("--criu-vm lima"));
        assert!(unsupported_vm_flags_error("fuzz-inputs", false, None).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn verify_cache_without_cache_hit_is_inconclusive_exit_2() {
        use clap::Parser;

        #[derive(Parser)]
        struct Wrap {
            #[command(flatten)]
            args: VerifyCacheArgs,
        }

        let proj = mock_no_cache_project();
        let dir = proj.path().to_string_lossy().into_owned();
        let parsed =
            Wrap::try_parse_from(["verify-cache", "--dir", &dir, "--json", "--", "build"]).unwrap();
        let code = handle_verify_cache(&parsed.args).unwrap();
        assert_eq!(code, 2, "no FROM-CACHE hit must be inconclusive, not relocatable");

        let report = verify_build_cache(&VerifyCacheConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec!["build".to_string()],
            output_paths: Vec::new(),
            gradle_args: Vec::new(),
            max_diff_entries: 8,
        })
        .unwrap();
        assert_eq!(verify_cache_exit_code(&report), 2);
        let mut json_buf = Vec::new();
        write_verify_cache_output(&report, &[], true, &mut json_buf).unwrap();
        let json: Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(json["verdict"], "inconclusive");
        assert_eq!(json["relocatable"], false);
        assert_eq!(json["identicalOutputs"], 1);
        assert_eq!(json["diffs"].as_array().unwrap().len(), 0);
        let mut text_buf = Vec::new();
        write_verify_cache_output(&report, &[], false, &mut text_buf).unwrap();
        let text = String::from_utf8(text_buf).unwrap();
        assert!(text.contains("verdict=inconclusive relocatable=false"));
        assert!(text.contains("reason: no FROM-CACHE hit"));
    }

    #[test]
    fn handle_verify_cache_rejects_escaping_output_path_and_splits_verify_inputs_flags() {
        use clap::Parser;

        #[derive(Parser)]
        struct Vc {
            #[command(flatten)]
            args: VerifyCacheArgs,
        }
        let proj = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let dir = proj.path().to_string_lossy().into_owned();

        let bad_rel = Vc::try_parse_from([
            "verify-cache",
            "--dir",
            &dir,
            "--output-path",
            "../outside.jar",
        ])
        .unwrap();
        assert!(handle_verify_cache(&bad_rel.args).is_err());

        let bad_abs = Vc::try_parse_from([
            "verify-cache",
            "--dir",
            &dir,
            "--output-path",
            &outside.path().join("x.jar").to_string_lossy(),
        ])
        .unwrap();
        assert!(handle_verify_cache(&bad_abs.args).is_err());

        let (task, flags) = split_verify_inputs_task_and_flags(
            &[
                ":compileJava".to_string(),
                "--dry-run".to_string(),
                "-x".to_string(),
                ":compileJava".to_string(),
            ],
            &["--info".to_string()],
        );
        assert_eq!(task, ":compileJava");
        assert_eq!(
            flags,
            vec!["--info", "--dry-run", "-x", ":compileJava"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn handle_verify_inputs_returns_exit_2_on_dry_run_and_up_to_date() {
        use clap::Parser;
        use std::os::unix::fs::PermissionsExt;

        #[derive(Parser)]
        struct Vi {
            #[command(flatten)]
            args: VerifyInputsArgs,
        }

        let proj = tempdir().unwrap();
        fs::create_dir_all(proj.path().join("src/main/resources")).unwrap();
        fs::create_dir_all(proj.path().join("build/reports/rewind")).unwrap();
        fs::write(proj.path().join("settings.gradle"), "").unwrap();
        fs::write(proj.path().join("src/main/resources/a.txt"), "ok\n").unwrap();
        fs::write(
            proj.path().join("build/reports/rewind/cache-fingerprints.json"),
            r#"{"tasks":[{"taskPath":":custom","inputFiles":["src/main/resources/a.txt"]}]}"#,
        )
        .unwrap();
        let gradlew = proj.path().join("gradlew");
        fs::write(
            &gradlew,
            "#!/bin/sh\necho '> Task :custom UP-TO-DATE'\necho BUILD SUCCESSFUL\n",
        )
        .unwrap();
        fs::set_permissions(&gradlew, fs::Permissions::from_mode(0o755)).unwrap();

        let dir = proj.path().to_string_lossy().into_owned();
        let up_to_date = Vi::try_parse_from([
            "verify-inputs",
            "--dir",
            &dir,
            "--sandbox",
            "symlink",
            "--",
            ":custom",
        ])
        .unwrap();
        assert_eq!(handle_verify_inputs(&up_to_date.args).unwrap(), 2);

        let dry_run = Vi::try_parse_from([
            "verify-inputs",
            "--dir",
            &dir,
            "--sandbox",
            "symlink",
            "--",
            ":custom",
            "--dry-run",
        ])
        .unwrap();
        assert_eq!(handle_verify_inputs(&dry_run.args).unwrap(), 2);

        // When gradlew prints positive execution evidence (`> Task :custom`), exit code is 0.
        fs::write(
            &gradlew,
            "#!/bin/sh\necho '> Task :custom'\necho BUILD SUCCESSFUL\n",
        )
        .unwrap();
        fs::set_permissions(&gradlew, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(handle_verify_inputs(&up_to_date.args).unwrap(), 0);
    }
}
