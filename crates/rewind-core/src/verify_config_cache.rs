//! Automated 2-run Gradle Configuration Cache proof and diagnostic parser.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

use crate::verify_cache::{
    find_project_dir_override_flag, run_gradlew_command, strip_project_dir_override_args,
    GradleInvocation, GradleInvocationOutput,
};

/// How Gradle should handle configuration-cache problems during verification runs.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConfigCacheProblemsMode {
    #[default]
    Fail,
    Warn,
}

/// Configuration for the 2-run Gradle Configuration Cache proof (`verify_config_cache`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyConfigCacheConfig {
    pub project_dir: PathBuf,
    #[serde(default = "default_tasks")]
    pub tasks: Vec<String>,
    #[serde(default)]
    pub gradle_args: Vec<String>,
    #[serde(default)]
    pub problems_mode: ConfigCacheProblemsMode,
    #[serde(default = "default_true")]
    pub clear_cache_before_cold_run: bool,
    /// Append `--rerun-tasks` to the cold run only, so every requested task executes its
    /// actions (an UP-TO-DATE task never runs the code that may violate the configuration
    /// cache at execution time). The warm run stays without it and still proves reuse.
    #[serde(default)]
    pub rerun_tasks: bool,
}

impl Default for VerifyConfigCacheConfig {
    fn default() -> Self {
        Self {
            project_dir: PathBuf::from("."),
            tasks: default_tasks(),
            gradle_args: Vec::new(),
            problems_mode: ConfigCacheProblemsMode::Fail,
            clear_cache_before_cold_run: true,
            rerun_tasks: false,
        }
    }
}

fn default_tasks() -> Vec<String> {
    vec!["build".to_string()]
}

const fn default_true() -> bool {
    true
}

/// Classification of a Gradle Configuration Cache problem or cache-miss reason.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigCacheFindingKind {
    TaskProjectAccess,
    UnserializableObject,
    UndeclaredSystemProperty,
    UndeclaredEnvVar,
    UndeclaredFileInput,
    UndeclaredGradleProperty,
    ExternalProcessAtConfigTime,
    BuildListenerUnsupported,
    CacheInvalidatedBetweenRuns,
    IncompatibleTask,
    OtherProblem,
}

/// Single configuration-cache diagnostic parsed from console output or HTML/JSON reports.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigCacheFinding {
    pub kind: ConfigCacheFindingKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_name: Option<String>,
    pub message: String,
    pub remediation: String,
    pub source: String,
    /// First non-Gradle, non-JDK stack frame of the problem (from the report's `error`),
    /// i.e. the code that actually violated the configuration-cache contract.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub culprit_frame: Option<String>,
}

/// Summary of either the cold or warm Gradle invocation during verification.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigCacheRunSummary {
    pub label: String,
    pub args: Vec<String>,
    pub exit_code: i32,
    pub cache_stored: bool,
    pub cache_reused: bool,
    pub cache_discarded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_miss_reason: Option<String>,
    pub reported_problem_count: usize,
    /// Tasks that executed their actions (from "N actionable tasks: X executed, ..."; per-task
    /// lines when the summary line is absent). `None` when Gradle printed neither.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executed_tasks: Option<usize>,
    /// Tasks that did not execute (UP-TO-DATE / FROM-CACHE / NO-SOURCE / SKIPPED).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped_tasks: Option<usize>,
    /// Paths of skipped tasks when Gradle printed per-task lines.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_task_paths: Vec<String>,
}

/// How much of the requested task graph executed in the cold run.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionCoverage {
    /// Every task executed its actions: execution-time problems were checked.
    Full,
    /// Some tasks were skipped (UP-TO-DATE / FROM-CACHE / NO-SOURCE): their execution-time
    /// problems were not checked.
    Partial,
    /// No task executed: only configuration-time problems and store/reuse were checked.
    None,
    /// Gradle printed no task outcomes.
    #[default]
    Unknown,
}

/// What the cold run actually established about the configuration-cache entry.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigCacheProofMode {
    /// Cold run stored a fresh entry and the warm run reused it (full proof).
    StoreThenReuse,
    /// Cold run reused an entry that already existed (e.g. `--no-clear-cache`): only reuse
    /// was observed; problems recorded when that entry was originally stored are not re-checked.
    ReuseOnly,
    /// Cold run did not establish an unambiguous store+reuse or reuse-only proof (e.g. cold
    /// run neither stored nor reused, or warm reuse failed/was ambiguous).
    #[default]
    NotEstablished,
}

/// Result of the 2-run cold -> warm Gradle Configuration Cache verification.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyConfigCacheReport {
    pub passed: bool,
    /// `store_then_reuse`, `reuse_only` or `not_established` (see [`ConfigCacheProofMode`]).
    #[serde(default)]
    pub proof_mode: ConfigCacheProofMode,
    /// Tasks executed / skipped in the cold run (see [`ConfigCacheRunSummary`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executed_tasks: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped_tasks: Option<usize>,
    #[serde(default)]
    pub execution_coverage: ExecutionCoverage,
    /// `--rerun-tasks` on the cold run changed the configuration cache key, so reuse was
    /// proven with an extra store/reuse pair without it (`warmRun` is the final reuse run).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rerun_changed_cache_key: bool,
    pub cold_run: ConfigCacheRunSummary,
    pub warm_run: ConfigCacheRunSummary,
    pub report_files: Vec<String>,
    pub findings: Vec<ConfigCacheFinding>,
    pub incompatible_tasks: Vec<String>,
    pub undeclared_inputs: Vec<String>,
    pub remediations: Vec<String>,
    pub summary: String,
}

/// Return actionable Gradle Kotlin/Groovy remediation guidance for a configuration-cache finding.
pub fn remediation_for_finding(
    kind: ConfigCacheFindingKind,
    location: Option<&str>,
    input_name: Option<&str>,
) -> String {
    let loc_prefix = location
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!("At `{s}`: "))
        .unwrap_or_default();
    let input = input_name.map(str::trim).filter(|s| !s.is_empty());

    match kind {
        ConfigCacheFindingKind::TaskProjectAccess => format!(
            "{loc_prefix}Remove `Task.project` / `getProject()` calls at execution time; inject `@get:Inject abstract val layout: ProjectLayout` / `ObjectFactory` / `ExecOperations` / `FileSystemOperations` (or capture scalar values as `@Input` properties during configuration)."
        ),
        ConfigCacheFindingKind::UnserializableObject => format!(
            "{loc_prefix}Do not capture `Project`, `Task`, `Gradle`, `Configuration`, `Logger`, or other non-serializable Gradle model types on task fields or closures; pass serializable `@Input` / `Provider<T>` values or inject services via `@Inject`."
        ),
        ConfigCacheFindingKind::UndeclaredSystemProperty => match input {
            Some(name) => format!(
                "{loc_prefix}Replace direct `System.getProperty(\"{name}\")` reads at configuration time with `providers.systemProperty(\"{name}\")` (or declare it as a task `@Input` property) so Gradle tracks `{name}` cleanly."
            ),
            None => format!(
                "{loc_prefix}Replace direct `System.getProperty(...)` reads at configuration time with `providers.systemProperty(\"...\")` or task `@Input` properties."
            ),
        },
        ConfigCacheFindingKind::UndeclaredEnvVar => match input {
            Some(name) => format!(
                "{loc_prefix}Replace direct `System.getenv(\"{name}\")` reads at configuration time with `providers.environmentVariable(\"{name}\")` (or move the read into a task action / `ValueSource`) so `{name}` is tracked properly."
            ),
            None => format!(
                "{loc_prefix}Replace direct `System.getenv(...)` reads at configuration time with `providers.environmentVariable(\"...\")` or read environment variables lazily inside task actions."
            ),
        },
        ConfigCacheFindingKind::UndeclaredFileInput => match input {
            Some(name)
                if name.starts_with("..")
                    || name.starts_with('/')
                    || name.contains(".gradle/caches/") =>
            {
                format!(
                    "{loc_prefix}External cache/file `{name}` outside the project directory was read during configuration; avoid reading or mutating external cache files at configuration time (or disable/isolate the offending plugin during non-release builds)."
                )
            }
            Some(name) => format!(
                "{loc_prefix}Replace raw configuration-time file reads of `{name}` with `providers.fileContents(layout.projectDirectory.file(\"{name}\")).asText` (or a `ValueSource`), and declare task files via `@InputFile` / `@InputDirectory`."
            ),
            None => format!(
                "{loc_prefix}Replace raw configuration-time `File` / `Files` reads with `providers.fileContents(layout.projectDirectory.file(...))` (or a `ValueSource`), and declare task files via `@InputFile` / `@InputDirectory`."
            ),
        },
        ConfigCacheFindingKind::UndeclaredGradleProperty => match input {
            Some(name) => format!(
                "{loc_prefix}Read Gradle property `{name}` lazily via `providers.gradleProperty(\"{name}\")` (or a task `@Input`) instead of eager `project.findProperty(\"{name}\")` / `ext` lookups during configuration."
            ),
            None => format!(
                "{loc_prefix}Read Gradle properties lazily via `providers.gradleProperty(\"...\")` instead of eager `project.findProperty(...)` lookups at configuration time."
            ),
        },
        ConfigCacheFindingKind::ExternalProcessAtConfigTime => format!(
            "{loc_prefix}Avoid starting external processes (`Runtime.exec`, `ProcessBuilder`, `project.exec`) during configuration; run them inside a task action via `@Inject ExecOperations.exec {{ ... }}` or wrap unavoidable queries in `providers.exec {{ ... }}` / a `ValueSource`."
        ),
        ConfigCacheFindingKind::BuildListenerUnsupported => format!(
            "{loc_prefix}Remove `Gradle.buildFinished`, `TaskExecutionListener`, and `BuildListener` registrations; migrate to a shared `BuildService` implementing `OperationCompletionListener` + `AutoCloseable` via `BuildEventsListenerRegistry.onTaskCompletion(...)` (or `FlowAction` / `FlowScope`)."
        ),
        ConfigCacheFindingKind::CacheInvalidatedBetweenRuns => match input {
            Some(name) => format!(
                "{loc_prefix}Configuration cache was invalidated between runs because `{name}` changed; stabilize `{name}` across builds or replace eager reads with lazy `Provider` / `ValueSource` APIs."
            ),
            None => format!(
                "{loc_prefix}Configuration cache was invalidated between cold and warm runs; stabilize configuration-time inputs and build logic so identical invocations reuse the cached task graph."
            ),
        },
        ConfigCacheFindingKind::IncompatibleTask => match location.map(str::trim).filter(|s| !s.is_empty()) {
            Some(loc) => format!(
                "Refactor task `{loc}` to remove `notCompatibleWithConfigurationCache(...)` and replace unsafe `Project` / `Task` state with `@Inject` services (`ProjectLayout`, `ObjectFactory`, `ExecOperations`) and serializable `@Input` / `@Output*` properties."
            ),
            None => "Refactor the task to remove `notCompatibleWithConfigurationCache(...)` and replace unsafe `Project` / `Task` state with `@Inject` services (`ProjectLayout`, `ObjectFactory`, `ExecOperations`) and serializable `@Input` / `@Output*` properties.".to_string(),
        },
        ConfigCacheFindingKind::OtherProblem => format!(
            "{loc_prefix}Review the configuration-cache diagnostic and migrate imperative configuration logic to lazy `Provider` APIs, `@Inject` Gradle services, or task-action execution."
        ),
    }
}

/// Parse Gradle configuration-cache status lines, miss reasons, and problem lines from stdout/stderr.
pub fn parse_config_cache_stdout(
    stdout: &str,
    stderr: &str,
) -> (ConfigCacheRunSummary, Vec<ConfigCacheFinding>) {
    parse_config_cache_stdout_with_options(stdout, stderr, true)
}

fn parse_config_cache_stdout_with_options(
    stdout: &str,
    stderr: &str,
    include_cache_miss_findings: bool,
) -> (ConfigCacheRunSummary, Vec<ConfigCacheFinding>) {
    let mut summary = ConfigCacheRunSummary::default();
    let mut findings = Vec::new();
    let mut in_problems_section = false;

    for raw_line in stdout.lines().chain(stderr.lines()) {
        let cleaned = strip_ansi_escapes(raw_line);
        let line = cleaned.trim();
        if line.is_empty() {
            in_problems_section = false;
            continue;
        }

        if let Some((kind, problem_count)) = parse_cc_status_line(line) {
            match kind {
                CcStatusKind::Stored => summary.cache_stored = true,
                CcStatusKind::Reused => summary.cache_reused = true,
                CcStatusKind::Discarded => summary.cache_discarded = true,
            }
            if let Some(count) = problem_count {
                summary.reported_problem_count = summary.reported_problem_count.max(count);
            }
            continue;
        }

        if let Some(count) = parse_found_problem_count_line(line) {
            summary.reported_problem_count = summary.reported_problem_count.max(count);
            in_problems_section = true;
            continue;
        }

        if line.starts_with("See the complete report at ") || line.starts_with("> Task ") {
            in_problems_section = false;
            continue;
        }

        if let Some(reason) = extract_cache_miss_reason(line) {
            summary.cache_miss_reason = Some(reason.clone());
            if include_cache_miss_findings {
                let (kind, input_name) = classify_cache_miss_reason(&reason);
                let remediation = remediation_for_finding(kind, None, input_name.as_deref());
                findings.push(ConfigCacheFinding {
                    kind,
                    location: None,
                    input_name,
                    message: line.to_string(),
                    remediation,
                    source: "stdout".to_string(),
                    culprit_frame: None,
                });
            }
            continue;
        }

        if let Some(bullet_body) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
            if in_problems_section || looks_like_cc_problem_bullet(bullet_body) {
                findings.push(parse_problem_line(bullet_body, "stdout"));
            }
            continue;
        }

        if line.contains("not compatible with the configuration cache")
            || line.contains("notCompatibleWithConfigurationCache")
        {
            let location = extract_task_location(line);
            let kind = ConfigCacheFindingKind::IncompatibleTask;
            let remediation = remediation_for_finding(kind, location.as_deref(), None);
            findings.push(ConfigCacheFinding {
                kind,
                location,
                input_name: None,
                message: line.to_string(),
                remediation,
                source: "stdout".to_string(),
                culprit_frame: None,
            });
        }
    }

    let (executed, skipped, skipped_paths) = parse_task_outcomes(stdout, stderr);
    summary.executed_tasks = executed;
    summary.skipped_tasks = skipped;
    summary.skipped_task_paths = skipped_paths;

    dedup_findings(&mut findings);
    (summary, findings)
}

struct ParsedConfigCacheReport {
    findings: Vec<ConfigCacheFinding>,
    total_problem_count: usize,
    cache_action: Option<String>,
}

/// Parse Gradle's configuration-cache JSON diagnostic payload into [`ConfigCacheFinding`] items.
///
/// Benign `input`-only entries (without a `problem` or `error` field) are ignored so declared
/// configuration inputs do not create false-positive findings; use
/// [`parse_config_cache_report_inputs`] to inspect observed inputs.
pub fn parse_config_cache_report_json(
    json_text: &str,
    source_label: &str,
) -> Result<Vec<ConfigCacheFinding>> {
    Ok(parse_config_cache_report_json_detailed(json_text, source_label)?.findings)
}

fn parse_config_cache_report_json_detailed(
    json_text: &str,
    source_label: &str,
) -> Result<ParsedConfigCacheReport> {
    let root: Value = serde_json::from_str(json_text)
        .with_context(|| format!("failed to parse configuration-cache JSON ({source_label})"))?;

    let total_problem_count = extract_total_problem_count(&root);
    let cache_action = root
        .get("cacheAction")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    let mut findings = Vec::new();
    let entries = collect_diagnostic_entries(&root);

    for entry in entries {
        let problem_msg = non_empty_message_field(entry, "problem");
        let explicit_msg = non_empty_message_field(entry, "message")
            .or_else(|| non_empty_message_field(entry, "description"));
        let error_msg = entry
            .get("error")
            .filter(|v| !v.is_null())
            .map(extract_error_message)
            .filter(|s| !s.trim().is_empty());

        let Some(message) = problem_msg.or(explicit_msg).or(error_msg) else {
            continue;
        };

        let location = extract_location_from_diagnostic(entry);

        let (kind, mut input_name) = classify_problem_text(&message);
        if input_name.is_none() {
            if let Some(input_val) = entry.get("input") {
                let input_text = flatten_message_value(input_val);
                if !input_text.is_empty() {
                    input_name = extract_first_single_quoted(&input_text);
                }
            }
        }

        let culprit_frame = entry.get("error").and_then(extract_culprit_frame);
        let remediation = match culprit_frame.as_deref() {
            Some(frame) if !is_project_build_logic_frame(frame) => {
                third_party_remediation(frame, location.as_deref())
            }
            _ => remediation_for_finding(kind, location.as_deref(), input_name.as_deref()),
        };
        findings.push(ConfigCacheFinding {
            kind,
            location,
            input_name,
            message,
            remediation,
            source: source_label.to_string(),
            culprit_frame,
        });
    }

    dedup_findings(&mut findings);
    if total_problem_count > 0 && findings.is_empty() {
        let kind = ConfigCacheFindingKind::OtherProblem;
        findings.push(ConfigCacheFinding {
            kind,
            location: None,
            input_name: None,
            message: format!(
                "Gradle configuration cache report declared {total_problem_count} problem(s) (`totalProblemCount={total_problem_count}`) but included no diagnostic details"
            ),
            remediation: remediation_for_finding(kind, None, None),
            source: source_label.to_string(),
            culprit_frame: None,
        });
    }

    Ok(ParsedConfigCacheReport {
        findings,
        total_problem_count,
        cache_action,
    })
}

/// Inspect observed/declared configuration-cache `input` entries from a CC JSON report payload.
pub fn parse_config_cache_report_inputs(json_text: &str) -> Result<Vec<String>> {
    let root: Value = serde_json::from_str(json_text)
        .context("failed to parse configuration-cache JSON for inputs")?;

    let mut inputs = BTreeSet::new();
    for entry in collect_diagnostic_entries(&root) {
        if let Some(input_val) = entry.get("input").filter(|v| !v.is_null()) {
            let text = flatten_message_value(input_val);
            if !text.is_empty() {
                inputs.insert(text);
            }
        }
    }
    if let Some(arr) = root.get("inputs").and_then(Value::as_array) {
        for item in arr {
            let text = flatten_message_value(item);
            if !text.is_empty() {
                inputs.insert(text);
            }
        }
    }

    Ok(inputs.into_iter().collect())
}

/// Parse Gradle's `configuration-cache-report.html` by extracting the embedded JSON report data.
///
/// Supports both Gradle 7/8 (`// begin-report-data ... // end-report-data`) and
/// Gradle 9 (`<script type="application/json" id="diagnostics"> ... </script>`).
pub fn parse_config_cache_report_html(html: &str) -> Result<Vec<ConfigCacheFinding>> {
    Ok(parse_config_cache_report_html_detailed(html)?.findings)
}

fn parse_config_cache_report_html_detailed(html: &str) -> Result<ParsedConfigCacheReport> {
    const BEGIN_MARKER: &str = "// begin-report-data";
    const END_MARKER: &str = "// end-report-data";

    if let Some(begin_idx) = html.find(BEGIN_MARKER) {
        let after_begin = &html[begin_idx + BEGIN_MARKER.len()..];
        let end_idx = after_begin
            .find(END_MARKER)
            .context("configuration-cache HTML report missing '// end-report-data' marker")?;
        let json_payload = after_begin[..end_idx].trim().trim_end_matches(';').trim();
        return parse_config_cache_report_json_detailed(json_payload, "report-html");
    }

    const G9_DIAG_TAG: &str = "<script type=\"application/json\" id=\"diagnostics\">";
    const G9_DIAG_TAG_ALT: &str = "<script id=\"diagnostics\" type=\"application/json\">";
    if let Some((tag_idx, tag_len)) = html
        .find(G9_DIAG_TAG)
        .map(|i| (i, G9_DIAG_TAG.len()))
        .or_else(|| html.find(G9_DIAG_TAG_ALT).map(|i| (i, G9_DIAG_TAG_ALT.len())))
    {
        let after_tag = &html[tag_idx + tag_len..];
        let end_idx = after_tag
            .find("</script>")
            .context("Gradle 9 configuration-cache HTML report missing closing </script> for diagnostics")?;
        let json_payload = after_tag[..end_idx].trim();
        return parse_config_cache_report_json_detailed(json_payload, "report-html");
    }

    bail!(
        "configuration-cache HTML report missing '// begin-report-data' marker or Gradle 9 diagnostics script block"
    );
}

fn parse_config_cache_report_file_detailed(path: &Path) -> Result<ParsedConfigCacheReport> {
    let content = fs::read_to_string(path)
        .with_context(|| format!("failed to read report '{}'", path.display()))?;
    let is_html = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("html"));
    if is_html {
        parse_config_cache_report_html_detailed(&content)
    } else {
        parse_config_cache_report_json_detailed(&content, "report-json")
    }
}

/// Discover `configuration-cache-report.html` and `*.json` files under `build/reports/configuration-cache`.
pub fn discover_config_cache_reports(project_dir: &Path) -> Vec<PathBuf> {
    let reports_dir = project_dir
        .join("build")
        .join("reports")
        .join("configuration-cache");
    if !reports_dir.is_dir() {
        return Vec::new();
    }

    let mut found = Vec::new();
    for entry in WalkDir::new(&reports_dir).follow_links(false).into_iter().flatten() {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        let is_cc_html = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| name == "configuration-cache-report.html");
        let is_json = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"));
        if is_cc_html || is_json {
            found.push(path.to_path_buf());
        }
    }

    found.sort();
    found.dedup();
    found
}

/// Run the 2-run (cold -> warm) Gradle Configuration Cache proof using the real `gradlew` binary.
pub fn verify_config_cache(cfg: &VerifyConfigCacheConfig) -> Result<VerifyConfigCacheReport> {
    verify_config_cache_with(cfg, run_gradlew_command)
}

fn clear_configuration_cache_dir(project_dir: &Path) -> Result<()> {
    let canon_root = fs::canonicalize(project_dir).with_context(|| {
        format!(
            "failed to canonicalize project_dir '{}'",
            project_dir.display()
        )
    })?;
    let dot_gradle = project_dir.join(".gradle");
    let dot_gradle_meta = match fs::symlink_metadata(&dot_gradle) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(err).with_context(|| {
                format!("failed to inspect '{}'", dot_gradle.display())
            });
        }
    };

    if dot_gradle_meta.file_type().is_symlink() {
        let resolved = fs::canonicalize(&dot_gradle).ok();
        match resolved {
            Some(ref target) if target.starts_with(&canon_root) && target != &canon_root => bail!(
                "refusing to clear configuration cache: '{}' is a symlink targeting '{}' inside project_dir '{}'",
                dot_gradle.display(),
                target.display(),
                project_dir.display()
            ),
            _ => bail!(
                "refusing to clear configuration cache: '{}' is a symlink resolving outside project_dir '{}'",
                dot_gradle.display(),
                project_dir.display()
            ),
        }
    } else if !dot_gradle_meta.is_dir() {
        return Ok(());
    }

    let cc_dir = dot_gradle.join("configuration-cache");
    let cc_meta = match fs::symlink_metadata(&cc_dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(err).with_context(|| {
                format!("failed to inspect '{}'", cc_dir.display())
            });
        }
    };

    if cc_meta.file_type().is_symlink() {
        let resolved = fs::canonicalize(&cc_dir).ok();
        match resolved {
            Some(ref target) if target.starts_with(&canon_root) && target != &canon_root => {
                // Remove only the symlink entry itself so its target is never traversed or wiped.
                #[cfg(windows)]
                let res = fs::remove_file(&cc_dir).or_else(|_| fs::remove_dir(&cc_dir));
                #[cfg(not(windows))]
                let res = fs::remove_file(&cc_dir);
                res.with_context(|| {
                    format!(
                        "failed to remove symlinked configuration-cache entry '{}'",
                        cc_dir.display()
                    )
                })?;
                return Ok(());
            }
            _ => bail!(
                "refusing to clear configuration cache: '{}' is a symlink resolving outside project_dir '{}'",
                cc_dir.display(),
                project_dir.display()
            ),
        }
    }

    if !cc_meta.is_dir() {
        return Ok(());
    }

    let canon_cc = fs::canonicalize(&cc_dir).with_context(|| {
        format!(
            "failed to canonicalize configuration-cache directory '{}'",
            cc_dir.display()
        )
    })?;
    if !canon_cc.starts_with(&canon_root) || canon_cc == canon_root {
        bail!(
            "refusing to clear configuration cache: '{}' resolves outside project_dir '{}'",
            cc_dir.display(),
            project_dir.display()
        );
    }

    fs::remove_dir_all(&canon_cc).with_context(|| {
        format!(
            "failed to clear configuration-cache directory '{}'",
            cc_dir.display()
        )
    })?;
    Ok(())
}

/// Run the 2-run (cold -> warm) Gradle Configuration Cache proof using a custom/mock runner.
pub fn verify_config_cache_with<F>(
    cfg: &VerifyConfigCacheConfig,
    mut runner: F,
) -> Result<VerifyConfigCacheReport>
where
    F: FnMut(&GradleInvocation) -> Result<GradleInvocationOutput>,
{
    if !cfg.project_dir.is_dir() {
        bail!(
            "project_dir '{}' is not a directory",
            cfg.project_dir.display()
        );
    }
    if cfg.tasks.is_empty() {
        bail!("at least one Gradle task must be specified");
    }
    if let Some(flag) = find_project_dir_override_flag(&cfg.tasks, &cfg.gradle_args) {
        bail!(
            "Gradle flag '{}' overrides the project directory and cannot be used with configuration-cache verification; pass the target project root via `--dir` instead",
            flag
        );
    }
    if let Some(flag) = cfg
        .gradle_args
        .iter()
        .chain(cfg.tasks.iter())
        .find(|a| matches!(a.as_str(), "--dry-run" | "-m"))
    {
        bail!(
            "Gradle flag '{}' cannot be used with configuration-cache verification because it skips all task execution",
            flag
        );
    }

    if cfg.clear_cache_before_cold_run {
        clear_configuration_cache_dir(&cfg.project_dir)?;
    }

    let pre_existing_reports = snapshot_existing_reports(&cfg.project_dir);

    let args = build_gradle_args(cfg);

    // Run 1: Cold run (populate configuration cache). `--rerun-tasks` applies to it only.
    let mut cold_args = args.clone();
    if cfg.rerun_tasks && !cold_args.iter().any(|a| a == "--rerun-tasks") {
        cold_args.push("--rerun-tasks".to_string());
    }
    let cold_out = runner(&GradleInvocation {
        work_dir: cfg.project_dir.clone(),
        args: cold_args.clone(),
    })?;
    let (mut cold_run, cold_findings) =
        parse_config_cache_stdout_with_options(&cold_out.stdout, &cold_out.stderr, false);
    cold_run.label = "cold".to_string();
    cold_run.args = cold_args;
    cold_run.exit_code = cold_out.exit_code;

    let mut report_snap_cursor = snapshot_existing_reports(&cfg.project_dir);
    let (_, cold_fresh_reports) = fresh_report_paths(&cfg.project_dir, &pre_existing_reports);
    for path in &cold_fresh_reports {
        if let Ok(parsed) = parse_config_cache_report_file_detailed(path) {
            cold_run.reported_problem_count = cold_run
                .reported_problem_count
                .max(parsed.total_problem_count);
        }
    }

    let mut run_warm = |label: &str,
                        prev_reports: &mut BTreeMap<PathBuf, ReportFileSnapshot>|
     -> Result<(ConfigCacheRunSummary, Vec<ConfigCacheFinding>, bool)> {
        let warm_out = runner(&GradleInvocation {
            work_dir: cfg.project_dir.clone(),
            args: args.clone(),
        })?;
        let (mut parsed_warm, parsed_findings) =
            parse_config_cache_stdout_with_options(&warm_out.stdout, &warm_out.stderr, true);
        parsed_warm.label = label.to_string();
        parsed_warm.args = args.clone();
        parsed_warm.exit_code = warm_out.exit_code;
        let (_, step_fresh_reports) = fresh_report_paths(&cfg.project_dir, prev_reports);
        let mut step_report_has_findings = false;
        for path in &step_fresh_reports {
            if let Ok(parsed) = parse_config_cache_report_file_detailed(path) {
                parsed_warm.reported_problem_count = parsed_warm
                    .reported_problem_count
                    .max(parsed.total_problem_count);
                if !parsed.findings.is_empty() {
                    step_report_has_findings = true;
                }
            }
        }
        *prev_reports = snapshot_existing_reports(&cfg.project_dir);
        Ok((parsed_warm, parsed_findings, step_report_has_findings))
    };

    // Run 2: Warm run (verify configuration cache reuse).
    let mut rerun_changed_cache_key = false;
    let cold_unambiguous_failed_store = cold_run.cache_stored
        && !cold_run.cache_reused
        && !cold_run.cache_discarded;
    let (mut warm_run, warm_findings) =
        if (cold_run.exit_code == 0 && !cold_run.cache_discarded)
            || cold_unambiguous_failed_store
        {
            let (first_warm, first_findings, first_report_has_findings) =
                run_warm("warm", &mut report_snap_cursor)?;
            // If `--rerun-tasks` is part of the cache key, the warm run stores a fresh entry
            // (no invalidation reason). Prove reuse with one more run without it, but ONLY after
            // an unambiguous successful store.
            if cfg.rerun_tasks
                && first_warm.exit_code == 0
                && first_warm.cache_stored
                && !first_warm.cache_reused
                && !first_warm.cache_discarded
                && first_warm.cache_miss_reason.is_none()
                && first_findings.is_empty()
                && !first_report_has_findings
                && first_warm.reported_problem_count == 0
            {
                rerun_changed_cache_key = true;
                let (mut second_warm, mut second_findings, _) =
                    run_warm("warm-after-rerun-store", &mut report_snap_cursor)?;
                second_warm.reported_problem_count = second_warm
                    .reported_problem_count
                    .saturating_add(first_warm.reported_problem_count);
                second_warm.cache_discarded |= first_warm.cache_discarded;
                if first_warm.cache_reused && first_warm.cache_stored {
                    second_warm.cache_reused = true;
                    second_warm.cache_stored = true;
                }
                if second_warm.cache_miss_reason.is_none() {
                    second_warm.cache_miss_reason = first_warm.cache_miss_reason.clone();
                }
                let mut all = first_findings;
                all.append(&mut second_findings);
                (second_warm, all)
            } else {
                (first_warm, first_findings)
            }
        } else {
        (
            ConfigCacheRunSummary {
                label: "warm".to_string(),
                args: args.clone(),
                exit_code: cold_run.exit_code,
                cache_stored: false,
                cache_reused: false,
                cache_discarded: false,
                cache_miss_reason: Some(
                    "Cold run failed to store configuration cache entry".to_string(),
                ),
                reported_problem_count: 0,
                ..Default::default()
            },
            Vec::new(),
        )
    };

    let mut findings = cold_findings;
    findings.extend(warm_findings);

    let (all_report_paths, fresh_report_paths) =
        fresh_report_paths(&cfg.project_dir, &pre_existing_reports);
    let reported_paths = if !fresh_report_paths.is_empty() {
        &fresh_report_paths
    } else {
        &all_report_paths
    };
    let report_files: Vec<String> = reported_paths
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();

    // Only reports written by these two invocations (new path or changed mtime/len/content) are parsed:
    // a stale report from an earlier build must never be blamed for this run (A5:V03).
    let paths_to_parse: &[PathBuf] = &fresh_report_paths;
    let mut report_findings = Vec::new();
    let mut report_problem_count = 0usize;

    for path in paths_to_parse {
        if let Ok(parsed) = parse_config_cache_report_file_detailed(path) {
            report_problem_count = report_problem_count.max(parsed.total_problem_count);
            if parsed.total_problem_count > 0
                && cold_run.reported_problem_count == 0
                && warm_run.reported_problem_count == 0
            {
                if parsed.cache_action.as_deref() == Some("reusing") {
                    warm_run.reported_problem_count =
                        warm_run.reported_problem_count.max(parsed.total_problem_count);
                } else {
                    cold_run.reported_problem_count =
                        cold_run.reported_problem_count.max(parsed.total_problem_count);
                }
            }
            report_findings.extend(parsed.findings);
        }
    }
    // The report carries the stack and the culprit frame: it supersedes the console bullet
    // for the same problem (same kind at the same task/location).
    findings.retain(|f| {
        f.source != "stdout"
            || !report_findings.iter().any(|r| {
                r.kind == f.kind
                    && normalize_finding_location(r.location.as_deref())
                        == normalize_finding_location(f.location.as_deref())
            })
    });
    findings.extend(report_findings);

    dedup_findings(&mut findings);

    // Gradle printed a non-zero problem count (in stdout or report totalProblemCount) but neither
    // stdout nor any report file gave details: never let that become a clean pass. Record a
    // synthetic finding that explains it.
    let reported_problems = cold_run
        .reported_problem_count
        .max(warm_run.reported_problem_count)
        .max(report_problem_count);
    if reported_problems > 0 && findings.is_empty() {
        let kind = ConfigCacheFindingKind::OtherProblem;
        findings.push(ConfigCacheFinding {
            kind,
            location: None,
            input_name: None,
            message: format!(
                "Gradle reported {reported_problems} configuration cache problem(s) but no detail report was found (cold run: {}, warm run: {})",
                cold_run.reported_problem_count, warm_run.reported_problem_count
            ),
            remediation: remediation_for_finding(kind, None, None),
            source: "problem-count".to_string(),
            culprit_frame: None,
        });
    }

    let mut incompatible_task_set = BTreeSet::new();
    let mut undeclared_input_set = BTreeSet::new();
    let mut remediation_set = BTreeSet::new();

    for finding in &findings {
        if let Some(loc) = &finding.location {
            if finding.kind == ConfigCacheFindingKind::IncompatibleTask || loc.starts_with(':') {
                incompatible_task_set.insert(loc.clone());
            }
        }
        if let Some(input) = &finding.input_name {
            undeclared_input_set.insert(input.clone());
        }
        remediation_set.insert(finding.remediation.clone());
    }

    let execution_coverage = match (cold_run.executed_tasks, cold_run.skipped_tasks) {
        (Some(0), Some(_)) => ExecutionCoverage::None,
        (Some(_), Some(0)) => ExecutionCoverage::Full,
        (Some(_), Some(_)) => ExecutionCoverage::Partial,
        _ => ExecutionCoverage::Unknown,
    };
    let has_executed_tasks = cold_run.executed_tasks.is_some_and(|n| n > 0);

    let cold_contradictory_status = cold_run.cache_reused && cold_run.cache_stored;
    let warm_contradictory_status = warm_run.cache_reused && warm_run.cache_stored;

    let cold_unambiguous_store = cold_run.exit_code == 0
        && cold_run.cache_stored
        && !cold_run.cache_reused
        && !cold_run.cache_discarded
        && cold_run.reported_problem_count == 0;
    let cold_unambiguous_reuse = cold_run.exit_code == 0
        && cold_run.cache_reused
        && !cold_run.cache_stored
        && !cold_run.cache_discarded
        && cold_run.cache_miss_reason.is_none()
        && cold_run.reported_problem_count == 0;
    let warm_unambiguous_reuse = warm_run.exit_code == 0
        && warm_run.cache_reused
        && !warm_run.cache_stored
        && !warm_run.cache_discarded
        && warm_run.cache_miss_reason.is_none()
        && warm_run.reported_problem_count == 0
        && report_problem_count == 0
        && findings.is_empty();

    let proof_mode = if !warm_unambiguous_reuse {
        ConfigCacheProofMode::NotEstablished
    } else if cold_unambiguous_store {
        ConfigCacheProofMode::StoreThenReuse
    } else if cold_unambiguous_reuse {
        ConfigCacheProofMode::ReuseOnly
    } else {
        ConfigCacheProofMode::NotEstablished
    };

    // Derive `passed` directly from `proof_mode` so ambiguous or unestablished proofs
    // can never be reported as passing.
    let store_and_reuse_ok = proof_mode != ConfigCacheProofMode::NotEstablished;
    let passed = store_and_reuse_ok && has_executed_tasks;

    if store_and_reuse_ok && !has_executed_tasks {
        let msg = if execution_coverage == ExecutionCoverage::None {
            "No tasks executed in the cold run (all tasks were UP-TO-DATE / FROM-CACHE / SKIPPED); rerun `rewind build verify config-cache --rerun-tasks` so execution-time configuration cache problems are checked."
        } else {
            "No task execution evidence was observed in the cold run output (executionCoverage=unknown); ensure console output is not suppressed (`--quiet`/`-q`) and rerun `rewind build verify config-cache --rerun-tasks`."
        };
        remediation_set.insert(msg.to_string());
    }

    let cold_status_ok_or_contradictory = cold_run.exit_code == 0
        && (cold_run.cache_stored || cold_run.cache_reused)
        && !cold_run.cache_discarded
        && cold_run.reported_problem_count == 0;
    let warm_status_ok_or_contradictory = warm_run.exit_code == 0
        && warm_run.cache_reused
        && !warm_run.cache_discarded
        && warm_run.cache_miss_reason.is_none()
        && warm_run.reported_problem_count == 0;
    let only_contradictory = (cold_contradictory_status || warm_contradictory_status)
        && cold_status_ok_or_contradictory
        && warm_status_ok_or_contradictory
        && findings.is_empty();
    if cold_contradictory_status {
        remediation_set.insert(
            "Cold run reported contradictory configuration cache status (both cache reuse and cache store were observed); verify that no nested build stored or reused a separate entry and inspect the cold-run console output.".to_string(),
        );
    }
    if warm_contradictory_status {
        remediation_set.insert(
            "Warm run reported contradictory configuration cache status (both cache reuse and cache store were observed); verify that no nested build stored a new entry and inspect the warm-run console output.".to_string(),
        );
    }

    let incompatible_tasks: Vec<String> = incompatible_task_set.into_iter().collect();
    let undeclared_inputs: Vec<String> = undeclared_input_set.into_iter().collect();
    let remediations: Vec<String> = remediation_set.into_iter().collect();

    let mut summary = if only_contradictory {
        match (cold_contradictory_status, warm_contradictory_status) {
            (true, true) => "Configuration cache proof INCONCLUSIVE: both cold and warm runs reported contradictory configuration cache evidence (both cache_reused and cache_stored were observed); pure cache store/reuse could not be verified.".to_string(),
            (true, false) => "Configuration cache proof INCONCLUSIVE: cold run reported contradictory configuration cache evidence (both cache_reused and cache_stored were observed); pure cache store/reuse could not be verified.".to_string(),
            (false, true) => "Configuration cache proof INCONCLUSIVE: warm run reported contradictory configuration cache evidence (both cache_reused and cache_stored were observed); pure cache reuse could not be verified.".to_string(),
            (false, false) => unreachable!(),
        }
    } else if store_and_reuse_ok && !has_executed_tasks {
        if execution_coverage == ExecutionCoverage::None {
            let skipped = cold_run.skipped_tasks.unwrap_or(0);
            let named = if cold_run.skipped_task_paths.is_empty() {
                String::new()
            } else {
                format!(" ({})", cold_run.skipped_task_paths.join(", "))
            };
            format!(
                "Configuration cache proof INCONCLUSIVE: store/reuse succeeded, but NO task executed in the cold run (executionCoverage=none, {skipped} skipped task(s){named}): execution-time configuration cache problems were not checked; rerun with --rerun-tasks."
            )
        } else {
            "Configuration cache proof INCONCLUSIVE: store/reuse succeeded, but no task execution evidence was observed in the cold run (executionCoverage=unknown): execution-time configuration cache problems were not verified; ensure console output is not suppressed and rerun with --rerun-tasks."
                .to_string()
        }
    } else {
        build_summary(
            passed,
            proof_mode,
            &cfg.tasks,
            &cold_run,
            &warm_run,
            &findings,
            &incompatible_tasks,
            &undeclared_inputs,
        )
    };
    if passed && execution_coverage == ExecutionCoverage::Partial {
        let skipped = cold_run.skipped_tasks.unwrap_or(0);
        let total = skipped + cold_run.executed_tasks.unwrap_or(0);
        let named = if cold_run.skipped_task_paths.is_empty() {
            String::new()
        } else {
            format!(" ({})", cold_run.skipped_task_paths.join(", "))
        };
        summary = format!(
            "{summary} {skipped} of {total} task(s) were skipped in the cold run (up-to-date / from-cache / no-source){named}: their execution-time configuration cache problems were not checked; rerun with --rerun-tasks."
        );
    }
    if rerun_changed_cache_key {
        summary = format!(
            "{summary} Note: --rerun-tasks changed the configuration cache key, so reuse was proven with an extra store/reuse pair without it."
        );
    }
    if let Some(ref miss) = cold_run.cache_miss_reason {
        summary = format!(
            "{summary} Note: cold run invalidated a prior configuration cache entry ({miss})."
        );
    }

    Ok(VerifyConfigCacheReport {
        passed,
        proof_mode,
        executed_tasks: cold_run.executed_tasks,
        skipped_tasks: cold_run.skipped_tasks,
        execution_coverage,
        rerun_changed_cache_key,
        cold_run,
        warm_run,
        report_files,
        findings,
        incompatible_tasks,
        undeclared_inputs,
        remediations,
        summary,
    })
}

fn build_gradle_args(cfg: &VerifyConfigCacheConfig) -> Vec<String> {
    let clean_tasks = strip_project_dir_override_args(&cfg.tasks);
    let clean_gradle_args = strip_project_dir_override_args(&cfg.gradle_args);
    let mut args = clean_tasks;
    if !clean_gradle_args
        .iter()
        .any(|arg| arg == "--configuration-cache")
    {
        args.push("--configuration-cache".to_string());
    }
    if cfg.problems_mode == ConfigCacheProblemsMode::Warn
        && !clean_gradle_args
            .iter()
            .any(|arg| arg.starts_with("--configuration-cache-problems"))
    {
        args.push("--configuration-cache-problems=warn".to_string());
    }
    if !clean_gradle_args
        .iter()
        .any(|arg| arg == "--daemon" || arg == "--no-daemon")
    {
        args.push("--no-daemon".to_string());
    }
    if !clean_gradle_args
        .iter()
        .any(|arg| arg == "--console" || arg.starts_with("--console="))
    {
        args.push("--console=plain".to_string());
    }
    args.extend(clean_gradle_args);
    args
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ReportFileSnapshot {
    mtime: Option<SystemTime>,
    len: Option<u64>,
    content_sha256: Option<[u8; 32]>,
}

fn snapshot_report_file(path: &Path) -> ReportFileSnapshot {
    let meta = fs::metadata(path).ok();
    let mtime = meta.as_ref().and_then(|m| m.modified().ok());
    let len = meta.as_ref().map(|m| m.len());
    let content_sha256 = fs::read(path).ok().map(|bytes| {
        let digest = Sha256::digest(&bytes);
        let mut hash = [0u8; 32];
        hash.copy_from_slice(&digest);
        hash
    });
    ReportFileSnapshot {
        mtime,
        len,
        content_sha256,
    }
}

fn snapshot_existing_reports(project_dir: &Path) -> BTreeMap<PathBuf, ReportFileSnapshot> {
    discover_config_cache_reports(project_dir)
        .into_iter()
        .map(|p| {
            let snap = snapshot_report_file(&p);
            (p, snap)
        })
        .collect()
}

fn fresh_report_paths(
    project_dir: &Path,
    pre_existing: &BTreeMap<PathBuf, ReportFileSnapshot>,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let all = discover_config_cache_reports(project_dir);
    let fresh = all
        .iter()
        .filter(|p| match pre_existing.get(*p) {
            None => true,
            Some(old_snap) => snapshot_report_file(p) != *old_snap,
        })
        .cloned()
        .collect();
    (all, fresh)
}

#[allow(clippy::too_many_arguments)]
fn build_summary(
    passed: bool,
    proof_mode: ConfigCacheProofMode,
    tasks: &[String],
    cold_run: &ConfigCacheRunSummary,
    warm_run: &ConfigCacheRunSummary,
    findings: &[ConfigCacheFinding],
    incompatible_tasks: &[String],
    undeclared_inputs: &[String],
) -> String {
    if passed {
        let problems = format!(
            "{} problem(s) reported in the cold run and {} in the warm run",
            cold_run.reported_problem_count, warm_run.reported_problem_count
        );
        return if proof_mode == ConfigCacheProofMode::ReuseOnly {
            format!(
                "Configuration cache reuse check PASSED (reuse_only, not a store-then-reuse proof): cold run reused an existing entry and warm run reused it for [{}] with {problems}; problems recorded when that entry was stored were not re-checked (rerun without --no-clear-cache for a full proof).",
                tasks.join(", ")
            )
        } else {
            format!(
                "Configuration cache proof PASSED: cold run stored cache and warm run reused cache for [{}] with {problems}.",
                tasks.join(", ")
            )
        };
    }

    let mut reasons = Vec::new();
    if cold_run.exit_code != 0 {
        reasons.push(format!("cold run exited {}", cold_run.exit_code));
    } else if !cold_run.cache_stored && !cold_run.cache_reused {
        reasons.push("cold run did not store configuration cache".to_string());
    } else if cold_run.cache_stored && cold_run.cache_reused {
        reasons.push(
            "cold run reported contradictory configuration cache status (both reused and stored)"
                .to_string(),
        );
    } else if cold_run.cache_reused {
        if let Some(miss) = &cold_run.cache_miss_reason {
            reasons.push(format!("cold run reported a cache miss ({miss})"));
        }
    }
    if cold_run.reported_problem_count > 0 {
        reasons.push(format!(
            "cold run reported {} configuration cache problem(s)",
            cold_run.reported_problem_count
        ));
    }
    if warm_run.reported_problem_count > 0 {
        reasons.push(format!(
            "warm run reported {} configuration cache problem(s)",
            warm_run.reported_problem_count
        ));
    }
    if cold_run.cache_discarded {
        reasons.push("cold run discarded configuration cache".to_string());
    }
    if warm_run.exit_code != 0 && cold_run.exit_code == 0 {
        reasons.push(format!("warm run exited {}", warm_run.exit_code));
    } else if !warm_run.cache_reused {
        if let Some(miss) = &warm_run.cache_miss_reason {
            reasons.push(format!("warm run missed cache ({miss})"));
        } else {
            reasons.push("warm run did not reuse configuration cache".to_string());
        }
    } else if warm_run.cache_stored {
        reasons.push(
            "warm run reported contradictory configuration cache status (both reused and stored)"
                .to_string(),
        );
    } else if let Some(miss) = &warm_run.cache_miss_reason {
        reasons.push(format!("warm run reported a cache miss ({miss})"));
    }
    if warm_run.cache_discarded {
        reasons.push("warm run discarded configuration cache".to_string());
    }
    if !findings.is_empty() {
        reasons.push(format!("{} finding(s)", findings.len()));
    }
    if !incompatible_tasks.is_empty() {
        reasons.push(format!("{} incompatible task(s)", incompatible_tasks.len()));
    }
    if !undeclared_inputs.is_empty() {
        reasons.push(format!("{} undeclared input(s)", undeclared_inputs.len()));
    }
    if reasons.is_empty() {
        reasons.push("configuration cache proof could not be established".to_string());
    }

    format!("Configuration cache proof FAILED: {}.", reasons.join("; "))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CcStatusKind {
    Stored,
    Reused,
    Discarded,
}

fn parse_cc_status_line(line: &str) -> Option<(CcStatusKind, Option<usize>)> {
    if line == "Reusing configuration cache." || line == "Reusing configuration cache" {
        return Some((CcStatusKind::Reused, None));
    }
    let after = line.strip_prefix("Configuration cache entry ")?;
    let (kind, rest) = if let Some(r) = after.strip_prefix("stored") {
        (CcStatusKind::Stored, r)
    } else if let Some(r) = after.strip_prefix("reused") {
        (CcStatusKind::Reused, r)
    } else if let Some(r) = after.strip_prefix("discarded") {
        (CcStatusKind::Discarded, r)
    } else {
        return None;
    };
    let rest = rest.strip_suffix('.').unwrap_or(rest);
    if rest.is_empty() {
        return Some((kind, None));
    }
    let with_body = rest.strip_prefix(" with ")?;
    let (count_tok, unit) = with_body.split_once(' ')?;
    if count_tok.is_empty() || !count_tok.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if unit != "problem" && unit != "problems" {
        return None;
    }
    let count = count_tok.parse::<usize>().ok()?;
    Some((kind, Some(count)))
}

fn parse_found_problem_count_line(line: &str) -> Option<usize> {
    let (count_tok, after_count) = line.split_once(char::is_whitespace)?;
    if count_tok.is_empty() || !count_tok.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let count = count_tok.parse::<usize>().ok()?;
    let rest = after_count.trim_start().to_ascii_lowercase();
    let after_unit = rest
        .strip_prefix("problems ")
        .or_else(|| rest.strip_prefix("problem "))?;
    let after_verb = after_unit
        .strip_prefix("was found ")
        .or_else(|| after_unit.strip_prefix("were found "))?;
    if after_verb.starts_with("storing the configuration cache")
        || after_verb.starts_with("reusing the configuration cache")
        || after_verb.starts_with("updating the configuration cache")
    {
        Some(count)
    } else {
        None
    }
}

fn parse_problem_count_line(line: &str) -> Option<usize> {
    parse_cc_status_line(line)
        .and_then(|(_, count)| count)
        .or_else(|| parse_found_problem_count_line(line))
}

fn extract_cache_miss_reason(line: &str) -> Option<String> {
    const MARKER: &str = "configuration cache cannot be reused because ";
    let lower = line.to_ascii_lowercase();
    let idx = lower.find(MARKER)?;
    let reason = line[idx + MARKER.len()..]
        .trim()
        .trim_end_matches('.')
        .trim();
    if reason.is_empty() {
        None
    } else {
        Some(reason.to_string())
    }
}

fn classify_cache_miss_reason(reason: &str) -> (ConfigCacheFindingKind, Option<String>) {
    let lower = reason.to_ascii_lowercase();
    if lower.contains("environment variable") {
        let input = extract_quoted_after_ci(reason, "environment variable")
            .or_else(|| extract_first_single_quoted(reason));
        (ConfigCacheFindingKind::UndeclaredEnvVar, input)
    } else if lower.contains("system property") {
        let input = extract_quoted_after_ci(reason, "system property")
            .or_else(|| extract_first_single_quoted(reason));
        (ConfigCacheFindingKind::UndeclaredSystemProperty, input)
    } else if lower.contains("gradle property") {
        let input = extract_quoted_after_ci(reason, "gradle property")
            .or_else(|| extract_first_single_quoted(reason));
        (ConfigCacheFindingKind::UndeclaredGradleProperty, input)
    } else if lower.contains("file system entry")
        || lower.contains("input file")
        || lower.contains("file ")
        || lower.contains("directory ")
    {
        let input = extract_quoted_after_any_ci(
            reason,
            &["file system entry", "input file", "file", "directory"],
        )
        .or_else(|| extract_first_single_quoted(reason));
        (ConfigCacheFindingKind::UndeclaredFileInput, input)
    } else {
        let input = extract_first_single_quoted(reason);
        (ConfigCacheFindingKind::CacheInvalidatedBetweenRuns, input)
    }
}

fn split_cc_location_header_message(body: &str) -> Option<&str> {
    if let Some(rest) = body
        .strip_prefix("Unknown location:")
        .or_else(|| body.strip_prefix("Gradle runtime:"))
    {
        let mut msg = rest.trim();
        if let Some(after_line) = strip_line_prefix(msg) {
            msg = after_line;
        }
        return (!msg.is_empty()).then_some(msg);
    }

    let known_prefixes = [
        "Task '",
        "Task `",
        "Build file '",
        "Build file `",
        "Settings file '",
        "Settings file `",
        "Init script '",
        "Init script `",
        "Script '",
        "Script `",
        "Plugin class '",
        "Plugin class `",
        "Plugin '",
        "Plugin `",
        "Project '",
        "Project `",
        "Class '",
        "Class `",
    ];
    if !known_prefixes.iter().any(|p| body.starts_with(p)) {
        return None;
    }

    let mut in_quote: Option<char> = None;
    let mut saw_quote = false;
    for (idx, ch) in body.char_indices() {
        match in_quote {
            Some(q) => {
                if ch == q {
                    in_quote = None;
                    saw_quote = true;
                }
            }
            None => {
                if ch == '`' || ch == '\'' {
                    in_quote = Some(ch);
                } else if saw_quote && body[idx..].starts_with(": ") {
                    let mut rest = body[idx + 2..].trim();
                    if let Some(after_line) = strip_line_prefix(rest) {
                        rest = after_line;
                    }
                    return (!rest.is_empty()).then_some(rest);
                }
            }
        }
    }
    None
}

fn is_cc_problem_diagnostic_text(text: &str, has_location_header: bool) -> bool {
    let lower = text.to_ascii_lowercase();
    if has_location_header && (lower.contains(" is unsupported") || lower.contains("not supported with the configuration cache")) {
        return true;
    }
    if (lower.contains("at execution time")
        || lower.contains("at configuration time")
        || lower.contains("during execution")
        || lower.contains("during configuration"))
        && (lower.contains("unsupported")
            || lower.contains("disallowed")
            || lower.contains("cannot ")
            || lower.contains("not allowed"))
    {
        return true;
    }
    if (lower.contains("task.project") || lower.contains("task.getproject"))
        && (lower.contains("unsupported")
            || lower.contains("invocation of")
            || lower.contains("execution time"))
    {
        return true;
    }
    if lower.contains("cannot serialize object")
        || lower.contains("cannot serialize ")
        || lower.contains("not serializable")
        || lower.contains("unserializable")
    {
        return true;
    }
    if (lower.contains("registration of listener")
        || lower.contains("gradle.buildfinished")
        || lower.contains("taskexecutionlistener")
        || lower.contains("buildlistener"))
        && (lower.contains("unsupported")
            || lower.contains("disallowed")
            || lower.contains("not supported"))
    {
        return true;
    }
    if lower.contains("not compatible with the configuration cache")
        || lower.contains("notcompatiblewithconfigurationcache")
    {
        return true;
    }
    if lower.contains("configuration cache")
        && (lower.contains("cannot be reused")
            || lower.contains("not supported")
            || lower.contains("unsupported")
            || lower.contains("incompatible")
            || lower.contains("discarded")
            || lower.contains("problem")
            || lower.contains("failed to store")
            || lower.contains("disallowed"))
    {
        return true;
    }
    if (lower.contains("external process")
        || lower.contains("processbuilder")
        || lower.contains("runtime.exec"))
        && (lower.contains("unsupported")
            || lower.contains("at configuration time")
            || lower.contains("during configuration")
            || lower.contains("starting an external process")
            || lower.contains("cannot start")
            || lower.contains("disallowed")
            || lower.contains("configuration cache"))
    {
        return true;
    }
    (lower.contains("environment variable")
        || lower.contains("system property")
        || lower.contains("gradle property")
        || lower.contains("file system entry")
        || lower.contains("input file")
        || lower.contains("system.getenv")
        || lower.contains("system.getproperty"))
        && (lower.contains("unsupported")
            || lower.contains("at configuration time")
            || lower.contains("during configuration")
            || lower.contains("cannot be read")
            || lower.contains("cannot read")
            || lower.contains("cannot be reused")
            || lower.contains("undeclared")
            || lower.contains("valuesource")
            || lower.contains("value source"))
}

fn looks_like_cc_problem_bullet(body: &str) -> bool {
    if let Some(msg) = split_cc_location_header_message(body) {
        return is_cc_problem_diagnostic_text(msg, true);
    }
    is_cc_problem_diagnostic_text(body, false)
}

fn parse_problem_line(body: &str, source: &str) -> ConfigCacheFinding {
    let (location, message) = split_location_and_message(body);
    let (kind, input_name) = classify_problem_text(&message);
    let remediation = remediation_for_finding(kind, location.as_deref(), input_name.as_deref());
    ConfigCacheFinding {
        kind,
        location,
        input_name,
        message,
        remediation,
        source: source.to_string(),
        culprit_frame: None,
    }
}

fn split_location_and_message(body: &str) -> (Option<String>, String) {
    let location = extract_location_from_bullet(body);

    if let Some(rest) = body
        .strip_prefix("Unknown location:")
        .or_else(|| body.strip_prefix("Gradle runtime:"))
    {
        let mut msg = rest.trim();
        if let Some(after_line) = strip_line_prefix(msg) {
            msg = after_line;
        }
        return (location, msg.to_string());
    }

    let mut in_quote: Option<char> = None;
    let mut saw_quote = false;
    let mut split_at: Option<usize> = None;

    for (idx, ch) in body.char_indices() {
        match in_quote {
            Some(q) => {
                if ch == q {
                    in_quote = None;
                    saw_quote = true;
                }
            }
            None => {
                if ch == '`' || ch == '\'' {
                    in_quote = Some(ch);
                } else if saw_quote && body[idx..].starts_with(": ") {
                    split_at = Some(idx + 2);
                    break;
                }
            }
        }
    }

    let message_slice = if let Some(pos) = split_at {
        let mut rest = body[pos..].trim();
        if let Some(after_line) = strip_line_prefix(rest) {
            rest = after_line;
        }
        rest
    } else {
        body.trim()
    };

    (location, message_slice.to_string())
}

fn strip_line_prefix(text: &str) -> Option<&str> {
    let after_word = text.strip_prefix("line ")?;
    let colon_idx = after_word.find(": ")?;
    let digits = &after_word[..colon_idx];
    if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
        Some(after_word[colon_idx + 2..].trim_start())
    } else {
        None
    }
}

fn extract_location_from_bullet(body: &str) -> Option<String> {
    if body.starts_with("Unknown location") || body.starts_with("Gradle runtime") {
        return None;
    }
    let prefixes = [
        "Task ",
        "Build file ",
        "Settings file ",
        "Init script ",
        "Script ",
        "Plugin class ",
        "Plugin ",
        "Project ",
        "Class ",
    ];
    for prefix in prefixes {
        if let Some(rest) = body.strip_prefix(prefix) {
            // Gradle 8.x/9.x quotes the location with backticks: "Task `:jar` of type `...`: ...".
            if rest.starts_with('`') {
                if let Some(quoted) = extract_first_quoted(rest, '`') {
                    return Some(quoted);
                }
            }
            if let Some(quoted) = extract_first_single_quoted(rest) {
                return Some(quoted);
            }
        }
    }
    extract_task_location(body)
}

fn extract_task_location(text: &str) -> Option<String> {
    match (text.find("Task `"), text.find("Task '")) {
        (Some(bt_idx), Some(sq_idx)) => {
            if bt_idx <= sq_idx {
                extract_first_quoted(&text[bt_idx..], '`')
            } else {
                extract_first_quoted(&text[sq_idx..], '\'')
            }
        }
        (Some(bt_idx), None) => extract_first_quoted(&text[bt_idx..], '`'),
        (None, Some(sq_idx)) => extract_first_quoted(&text[sq_idx..], '\''),
        (None, None) => None,
    }
}

fn classify_problem_text(text: &str) -> (ConfigCacheFindingKind, Option<String>) {
    let lower = text.to_ascii_lowercase();

    if (lower.contains("task.project") || lower.contains("task.getproject"))
        && !lower.contains("cannot serialize")
    {
        return (ConfigCacheFindingKind::TaskProjectAccess, None);
    }

    if lower.contains("cannot serialize")
        || lower.contains("not serializable")
        || lower.contains("unserializable")
    {
        return (ConfigCacheFindingKind::UnserializableObject, None);
    }

    if lower.contains("not compatible with the configuration cache")
        || lower.contains("notcompatiblewithconfigurationcache")
    {
        return (ConfigCacheFindingKind::IncompatibleTask, None);
    }

    if lower.contains("registration of listener")
        || lower.contains("buildfinished")
        || lower.contains("taskexecutionlistener")
        || lower.contains("buildlistener")
        || (lower.contains("listener") && lower.contains("unsupported"))
    {
        return (ConfigCacheFindingKind::BuildListenerUnsupported, None);
    }

    if lower.contains("external process")
        || lower.contains("processbuilder")
        || lower.contains("runtime.exec")
    {
        let cmd = extract_first_single_quoted(text);
        return (ConfigCacheFindingKind::ExternalProcessAtConfigTime, cmd);
    }

    if lower.contains("environment variable") || lower.contains("system.getenv") {
        let input = extract_quoted_after_ci(text, "environment variable")
            .or_else(|| extract_first_single_quoted(text));
        return (ConfigCacheFindingKind::UndeclaredEnvVar, input);
    }

    if lower.contains("system property") || lower.contains("system.getproperty") {
        let input = extract_quoted_after_ci(text, "system property")
            .or_else(|| extract_first_single_quoted(text));
        return (ConfigCacheFindingKind::UndeclaredSystemProperty, input);
    }

    if lower.contains("gradle property") {
        let input = extract_quoted_after_ci(text, "gradle property")
            .or_else(|| extract_first_single_quoted(text));
        return (ConfigCacheFindingKind::UndeclaredGradleProperty, input);
    }

    if lower.contains("file system entry")
        || lower.contains("input file")
        || lower.contains("file '")
        || lower.contains("directory '")
        || lower.contains("read file")
        || lower.contains("file contents")
    {
        let input = extract_quoted_after_any_ci(
            text,
            &["file system entry", "input file", "file", "directory"],
        )
        .or_else(|| extract_first_single_quoted(text));
        return (ConfigCacheFindingKind::UndeclaredFileInput, input);
    }

    if lower.contains("cannot be reused") || lower.contains("invalidated") {
        let input = extract_first_single_quoted(text);
        return (ConfigCacheFindingKind::CacheInvalidatedBetweenRuns, input);
    }

    (ConfigCacheFindingKind::OtherProblem, None)
}

fn extract_total_problem_count(root: &Value) -> usize {
    for key in ["totalProblemCount", "total_problem_count", "problemCount"] {
        if let Some(n) = root.get(key).and_then(Value::as_u64) {
            return usize::try_from(n).unwrap_or(usize::MAX);
        }
    }
    if let Some(summary) = root.get("summary") {
        for key in ["totalProblemCount", "total_problem_count", "problemCount"] {
            if let Some(n) = summary.get(key).and_then(Value::as_u64) {
                return usize::try_from(n).unwrap_or(usize::MAX);
            }
        }
    }
    0
}

fn collect_diagnostic_entries<'a>(root: &'a Value) -> Vec<&'a Value> {
    let mut out = Vec::new();
    if let Some(arr) = root.as_array() {
        out.extend(arr.iter());
        return out;
    }
    if let Some(diag) = root.get("diagnostics") {
        if let Some(arr) = diag.as_array() {
            out.extend(arr.iter());
        } else if let Some(obj) = diag.as_object() {
            for key in ["problems", "entries", "items"] {
                if let Some(arr) = obj.get(key).and_then(Value::as_array) {
                    out.extend(arr.iter());
                }
            }
        }
    }
    if let Some(arr) = root.get("problems").and_then(Value::as_array) {
        out.extend(arr.iter());
    }
    out
}

fn extract_error_message(error_val: &Value) -> String {
    if let Some(s) = error_val.as_str() {
        return s.trim().to_string();
    }
    if let Some(obj) = error_val.as_object() {
        if let Some(summary) = obj.get("summary") {
            let flat = flatten_message_value(summary);
            if !flat.is_empty() {
                return flat;
            }
        }
        if let Some(parts) = obj.get("parts") {
            let flat = flatten_message_value(parts);
            if !flat.is_empty() {
                return flat;
            }
        }
        if let Some(message) = obj.get("message") {
            let flat = flatten_message_value(message);
            if !flat.is_empty() {
                return flat;
            }
        }
        if let Some(exception) = obj.get("exception").and_then(Value::as_str) {
            if let Some(first_line) = exception.lines().find(|l| !l.trim().is_empty()) {
                return first_line.trim().to_string();
            }
        }
    }
    String::new()
}

/// Collect raw text (`text` / `name` tokens, plain strings) of a report `error` value.
fn collect_raw_text(val: &Value, out: &mut String) {
    match val {
        Value::String(s) => out.push_str(s),
        Value::Array(arr) => arr.iter().for_each(|v| collect_raw_text(v, out)),
        Value::Object(obj) => {
            for key in ["text", "name"] {
                if let Some(s) = obj.get(key).and_then(Value::as_str) {
                    out.push_str(s);
                }
            }
            for key in ["parts", "summary"] {
                if let Some(v) = obj.get(key) {
                    out.push('\n');
                    collect_raw_text(v, out);
                }
            }
        }
        _ => {}
    }
}

const PLATFORM_FRAME_PREFIXES: &[&str] = &[
    "org.gradle.",
    "worker.org.gradle.",
    "java.",
    "javax.",
    "jdk.",
    "sun.",
    "com.sun.",
    "kotlin.",
    "org.jetbrains.kotlin.",
    "groovy.",
    "org.codehaus.groovy.",
    "org.apache.groovy.",
];

/// First stack frame of a report `error` (its `parts` stack, then its `summary`) that is not
/// Gradle, JDK, Kotlin or Groovy runtime code.
fn extract_culprit_frame(error_val: &Value) -> Option<String> {
    let mut raw = String::new();
    collect_raw_text(error_val, &mut raw);
    let mut pending_at = false;
    for line in raw.lines() {
        let line = line.trim();
        let frame = if let Some(rest) = line.strip_prefix("at ") {
            rest.trim()
        } else if pending_at && !line.is_empty() {
            // Summary tokens come as `at ` + `<frame>` on separate tokens.
            line
        } else {
            pending_at = line == "at";
            continue;
        };
        pending_at = false;
        if frame.is_empty() || !frame.contains('(') {
            continue;
        }
        if PLATFORM_FRAME_PREFIXES.iter().any(|p| frame.starts_with(p)) {
            continue;
        }
        return Some(frame.to_string());
    }
    None
}

/// Heuristic: is this frame in the project's own build scripts (Groovy/Kotlin DSL script
/// classes live in the default package and point at a `.gradle` / `.gradle.kts` file)?
/// A fully qualified class compiled from a `.java`/`.kt`/`.groovy` source is plugin code.
fn is_project_build_logic_frame(frame: &str) -> bool {
    let (class_and_method, file) = match frame.split_once('(') {
        Some((c, rest)) => (c, rest.trim_end_matches(')')),
        None => (frame, ""),
    };
    let file = file.rsplit_once(':').map_or(file, |(f, _)| f);
    if file.ends_with(".gradle") || file.ends_with(".gradle.kts") || file.ends_with(".kts") {
        return true;
    }
    if frame.contains("/buildSrc/") {
        return true;
    }
    // Script classes have no package: `build_abc123$_run_closure1.doCall`, `Build_gradle.<init>`.
    let class = class_and_method
        .rsplit_once('.')
        .map_or(class_and_method, |(c, _)| c);
    !class.contains('.')
}

fn third_party_remediation(frame: &str, location: Option<&str>) -> String {
    let task = location
        .map(str::trim)
        .filter(|l| l.starts_with(':'))
        .map(|l| format!("task `{l}`"))
        .unwrap_or_else(|| "the affected task".to_string());
    format!(
        "The violating call is in plugin code outside this project's build scripts (`{frame}`), not in your build logic. If it is a third-party plugin, upgrade it to a configuration-cache compatible release, or until then mark {task} with `notCompatibleWithConfigurationCache(\"<plugin> is not configuration-cache compatible\")`; if it is your own buildSrc/included-build plugin, fix the call there."
    )
}

fn strip_ansi_escapes(s: &str) -> String {
    if !s.contains('\x1b') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

fn is_valid_gradle_task_path(tok: &str) -> bool {
    tok.strip_prefix(':')
        .is_some_and(|rest| !rest.is_empty() && rest.split(':').all(|seg| !seg.is_empty()))
}

/// Parse Gradle task outcomes: `(executed, skipped, skipped_task_paths)`.
///
/// Primary source: the `N actionable task(s): X executed, Y up-to-date, ...` line. Per-task
/// `> Task :x UP-TO-DATE|FROM-CACHE|NO-SOURCE|SKIPPED` lines and dry-run `:x SKIPPED` lines
/// provide the skipped paths and the counts when the summary line is absent.
fn parse_task_outcomes(stdout: &str, stderr: &str) -> (Option<usize>, Option<usize>, Vec<String>) {
    const SKIPPED: [&str; 4] = ["UP-TO-DATE", "FROM-CACHE", "NO-SOURCE", "SKIPPED"];
    let mut summary: Option<(usize, usize)> = None;
    let mut executed_lines = 0usize;
    let mut skipped_paths = Vec::new();
    let mut saw_task_line = false;
    for raw_line in stdout.lines().chain(stderr.lines()) {
        let cleaned = strip_ansi_escapes(raw_line);
        let line = cleaned.trim();
        if let Some(rest) = line.strip_prefix("> Task ") {
            let mut parts = rest.split_whitespace();
            let Some(path) = parts.next() else { continue };
            saw_task_line = true;
            match parts.last() {
                Some(outcome) if SKIPPED.contains(&outcome) => skipped_paths.push(path.to_string()),
                _ => executed_lines += 1,
            }
            continue;
        }
        // Gradle `--dry-run` / `-m` prints `:path SKIPPED` without a `> Task ` prefix.
        let mut dry_parts = line.split_whitespace();
        if let (Some(tok0), Some(tok1), None) =
            (dry_parts.next(), dry_parts.next(), dry_parts.next())
        {
            if tok1 == "SKIPPED" && is_valid_gradle_task_path(tok0) {
                saw_task_line = true;
                skipped_paths.push(tok0.to_string());
                continue;
            }
        }
        let Some(idx) = line.find(" actionable task") else {
            continue;
        };
        let Ok(total) = line[..idx].trim().parse::<usize>() else {
            continue;
        };
        let executed = line
            .split_once(':')
            .map(|(_, counts)| {
                counts
                    .split(',')
                    .filter_map(|c| {
                        let mut it = c.split_whitespace();
                        let n = it.next()?.parse::<usize>().ok()?;
                        it.next().filter(|w| w.starts_with("executed")).map(|_| n)
                    })
                    .sum::<usize>()
            })
            .unwrap_or(0);
        summary = Some((executed, total.saturating_sub(executed)));
    }
    match summary {
        Some((executed, skipped)) => (Some(executed), Some(skipped), skipped_paths),
        None if saw_task_line => (Some(executed_lines), Some(skipped_paths.len()), skipped_paths),
        None => (None, None, skipped_paths),
    }
}

fn non_empty_message_field(entry: &Value, key: &str) -> Option<String> {
    entry
        .get(key)
        .filter(|v| !v.is_null())
        .map(flatten_message_value)
        .filter(|s| !s.trim().is_empty())
}

fn flatten_message_value(val: &Value) -> String {
    match val {
        Value::String(s) => s.trim().to_string(),
        Value::Array(arr) => {
            let mut buf = String::new();
            for token in arr {
                append_message_token(&mut buf, token);
            }
            buf.trim().to_string()
        }
        Value::Object(obj) => {
            if let Some(text) = obj.get("text").and_then(Value::as_str) {
                text.trim().to_string()
            } else if let Some(name) = obj.get("name").and_then(Value::as_str) {
                format_quoted_token(name)
            } else if let Some(ty) = obj.get("type").and_then(Value::as_str) {
                format_quoted_token(ty)
            } else if let Some(parts) = obj.get("parts") {
                flatten_message_value(parts)
            } else {
                String::new()
            }
        }
        _ => String::new(),
    }
}

fn append_message_token(buf: &mut String, token: &Value) {
    match token {
        Value::String(s) => buf.push_str(s),
        Value::Object(obj) => {
            if let Some(text) = obj.get("text").and_then(Value::as_str) {
                buf.push_str(text);
            } else if let Some(name) = obj.get("name").and_then(Value::as_str) {
                append_quoted_token(buf, name);
            } else if let Some(ty) = obj.get("type").and_then(Value::as_str) {
                append_quoted_token(buf, ty);
            } else if let Some(value) = obj.get("value").and_then(Value::as_str) {
                append_quoted_token(buf, value);
            }
        }
        _ => {}
    }
}

fn append_quoted_token(buf: &mut String, raw: &str) {
    if (raw.starts_with('\'') && raw.ends_with('\'')) || buf.ends_with('\'') {
        buf.push_str(raw);
    } else {
        buf.push('\'');
        buf.push_str(raw);
        buf.push('\'');
    }
}

fn format_quoted_token(raw: &str) -> String {
    if raw.starts_with('\'') && raw.ends_with('\'') {
        raw.to_string()
    } else {
        format!("'{raw}'")
    }
}

fn extract_location_from_diagnostic(entry: &Value) -> Option<String> {
    if let Some(trace) = entry.get("trace").and_then(Value::as_array) {
        let priority_kinds = ["Task", "BuildLogic", "Script", "Plugin", "Project"];
        for wanted in priority_kinds {
            for item in trace {
                let kind = item.get("kind").and_then(Value::as_str).unwrap_or("");
                if kind.eq_ignore_ascii_case(wanted) {
                    if let Some(loc) = trace_entry_location(item) {
                        return Some(loc);
                    }
                }
            }
        }
        for item in trace {
            let kind = item.get("kind").and_then(Value::as_str).unwrap_or("");
            if !kind.eq_ignore_ascii_case("Unknown") {
                if let Some(loc) = trace_entry_location(item) {
                    return Some(loc);
                }
            }
        }
    }

    for key in ["location", "task", "path"] {
        if let Some(s) = entry.get(key).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }

    None
}

fn trace_entry_location(item: &Value) -> Option<String> {
    for key in ["path", "location", "file", "class", "name"] {
        if let Some(s) = item.get(key).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn extract_first_quoted(text: &str, quote: char) -> Option<String> {
    let start = text.find(quote)?;
    let rest = &text[start + quote.len_utf8()..];
    let end = rest.find(quote)?;
    let inner = rest[..end].trim();
    if inner.is_empty() {
        None
    } else {
        Some(inner.to_string())
    }
}

fn extract_first_single_quoted(text: &str) -> Option<String> {
    extract_first_quoted(text, '\'')
}

fn extract_quoted_after_ci(text: &str, phrase: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let idx = lower.find(&phrase.to_ascii_lowercase())?;
    extract_first_single_quoted(&text[idx + phrase.len()..])
}

fn extract_quoted_after_any_ci(text: &str, phrases: &[&str]) -> Option<String> {
    for phrase in phrases {
        if let Some(found) = extract_quoted_after_ci(text, phrase) {
            return Some(found);
        }
    }
    None
}

fn normalize_finding_location(loc: Option<&str>) -> String {
    let raw = loc.unwrap_or("").trim();
    let lower = raw.to_ascii_lowercase();
    for prefix in ["build file '", "script '", "settings file '"] {
        if lower.starts_with(prefix) && raw.ends_with('\'') && raw.len() > prefix.len() + 1 {
            return raw[prefix.len()..raw.len() - 1].to_ascii_lowercase();
        }
    }
    lower
}

fn dedup_findings(findings: &mut Vec<ConfigCacheFinding>) {
    let mut deduped: Vec<ConfigCacheFinding> = Vec::with_capacity(findings.len());
    for finding in findings.drain(..) {
        let loc_key = normalize_finding_location(finding.location.as_deref());
        let msg_key = finding.message.trim().to_ascii_lowercase();
        if let Some(existing) = deduped.iter_mut().find(|e| {
            e.kind == finding.kind
                && normalize_finding_location(e.location.as_deref()) == loc_key
                && e.message.trim().to_ascii_lowercase() == msg_key
        }) {
            if existing.input_name.is_none() && finding.input_name.is_some() {
                existing.input_name = finding.input_name;
                existing.remediation = finding.remediation;
            }
        } else {
            deduped.push(finding);
        }
    }
    *findings = deduped;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use tempfile::TempDir;

    fn make_project_dir() -> TempDir {
        TempDir::new().expect("create temp project dir")
    }

    #[test]
    fn clean_two_run_proof_passes() {
        let dir = make_project_dir();
        let cfg = VerifyConfigCacheConfig {
            project_dir: dir.path().to_path_buf(),
            tasks: vec!["build".to_string()],
            gradle_args: vec!["--no-daemon".to_string()],
            problems_mode: ConfigCacheProblemsMode::Fail,
            clear_cache_before_cold_run: true,
            rerun_tasks: false,
        };

        let invocations = RefCell::new(Vec::new());
        let report = verify_config_cache_with(&cfg, |inv| {
            let mut list = invocations.borrow_mut();
            list.push(inv.clone());
            if list.len() == 1 {
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "Calculating task graph as no configuration cache is available for tasks: build\n\
                             > Task :compileJava\n\
                             > Task :build\n\
                             BUILD SUCCESSFUL in 2s\n\
                             Configuration cache entry stored."
                        .to_string(),
                    stderr: String::new(),
                })
            } else {
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "Reusing configuration cache.\n\
                             > Task :compileJava UP-TO-DATE\n\
                             > Task :build UP-TO-DATE\n\
                             BUILD SUCCESSFUL in 400ms\n\
                             Configuration cache entry reused."
                        .to_string(),
                    stderr: String::new(),
                })
            }
        })
        .expect("verify_config_cache_with should succeed");

        assert!(report.passed);
        assert!(report.findings.is_empty());
        assert!(report.incompatible_tasks.is_empty());
        assert!(report.undeclared_inputs.is_empty());
        assert!(report.cold_run.cache_stored);
        assert!(!report.cold_run.cache_reused);
        assert!(report.warm_run.cache_reused);
        assert!(report.summary.contains("PASSED"));
        assert_eq!(invocations.borrow().len(), 2);
        assert_eq!(invocations.borrow()[0].args, invocations.borrow()[1].args);
    }

    #[test]
    fn warm_run_miss_due_to_env_var_reports_finding_and_remediation() {
        let dir = make_project_dir();
        let cfg = VerifyConfigCacheConfig {
            project_dir: dir.path().to_path_buf(),
            ..Default::default()
        };

        let mut call = 0usize;
        let report = verify_config_cache_with(&cfg, |_| {
            call += 1;
            if call == 1 {
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :build\n1 actionable task: 1 executed\nConfiguration cache entry stored."
                        .to_string(),
                    stderr: String::new(),
                })
            } else {
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "Calculating task graph as configuration cache cannot be reused because environment variable 'CI_TIMESTAMP' has changed.\n\
                             Configuration cache entry stored."
                        .to_string(),
                    stderr: String::new(),
                })
            }
        })
        .expect("verify_config_cache_with should return report");

        assert!(!report.passed);
        assert!(!report.warm_run.cache_reused);
        assert_eq!(
            report.warm_run.cache_miss_reason.as_deref(),
            Some("environment variable 'CI_TIMESTAMP' has changed")
        );
        assert_eq!(report.undeclared_inputs, vec!["CI_TIMESTAMP".to_string()]);
        assert_eq!(report.findings.len(), 1);
        assert_eq!(
            report.findings[0].kind,
            ConfigCacheFindingKind::UndeclaredEnvVar
        );
        assert_eq!(
            report.findings[0].input_name.as_deref(),
            Some("CI_TIMESTAMP")
        );
        assert!(report.findings[0]
            .remediation
            .contains("providers.environmentVariable(\"CI_TIMESTAMP\")"));
        assert!(!report.remediations.is_empty());
    }

    #[test]
    fn warm_run_miss_due_to_file_reports_undeclared_file_input() {
        let dir = make_project_dir();
        let cfg = VerifyConfigCacheConfig {
            project_dir: dir.path().to_path_buf(),
            ..Default::default()
        };

        let mut call = 0usize;
        let report = verify_config_cache_with(&cfg, |_| {
            call += 1;
            if call == 1 {
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :build\n1 actionable task: 1 executed\nConfiguration cache entry stored."
                        .to_string(),
                    stderr: String::new(),
                })
            } else {
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "Calculating task graph as configuration cache cannot be reused because file 'version.txt' has changed.\n\
                             Configuration cache entry stored."
                        .to_string(),
                    stderr: String::new(),
                })
            }
        })
        .expect("verify_config_cache_with should return report");

        assert!(!report.passed);
        assert_eq!(report.findings.len(), 1);
        assert_eq!(
            report.findings[0].kind,
            ConfigCacheFindingKind::UndeclaredFileInput
        );
        assert_eq!(
            report.findings[0].input_name.as_deref(),
            Some("version.txt")
        );
        assert_eq!(report.undeclared_inputs, vec!["version.txt".to_string()]);
        assert!(report.findings[0]
            .remediation
            .contains("providers.fileContents"));
    }

    #[test]
    fn cold_run_incompatible_task_detected_and_skips_warm_run() {
        let dir = make_project_dir();
        let cfg = VerifyConfigCacheConfig {
            project_dir: dir.path().to_path_buf(),
            ..Default::default()
        };

        let mut calls = 0usize;
        let report = verify_config_cache_with(&cfg, |_| {
            calls += 1;
            Ok(GradleInvocationOutput {
                exit_code: 1,
                stdout: "1 problem was found storing the configuration cache.\n\
                         - Task ':app:badTask' of type 'BadTask': invocation of 'Task.project' at execution time is unsupported.\n\
                         Configuration cache entry discarded with 1 problem."
                    .to_string(),
                stderr: String::new(),
            })
        })
        .expect("verify_config_cache_with should return report");

        assert_eq!(calls, 1);
        assert!(!report.passed);
        assert!(report.cold_run.cache_discarded);
        assert_eq!(report.cold_run.reported_problem_count, 1);
        assert!(!report.warm_run.cache_reused);
        assert_eq!(
            report.warm_run.cache_miss_reason.as_deref(),
            Some("Cold run failed to store configuration cache entry")
        );
        assert_eq!(report.incompatible_tasks, vec![":app:badTask".to_string()]);
        assert_eq!(report.findings.len(), 1);
        assert_eq!(
            report.findings[0].kind,
            ConfigCacheFindingKind::TaskProjectAccess
        );
        assert!(report.findings[0].remediation.contains("ProjectLayout"));
    }

    #[test]
    fn html_report_parsing_ignores_benign_inputs_and_flattens_tokens() {
        let html = r#"<!DOCTYPE html>
<html>
<head><title>Gradle Configuration Cache</title></head>
<body>
<script type="text/javascript">
// begin-report-data
{
  "diagnostics": [
    {
      "trace": [
        { "kind": "Project", "path": ":" }
      ],
      "input": [
        { "text": "system property " },
        { "name": "java.version" }
      ],
      "error": null
    },
    {
      "trace": [
        { "kind": "Task", "path": ":app:badTask", "type": "BadTask" },
        { "kind": "BuildLogic", "location": "build.gradle.kts", "line": 42 }
      ],
      "problem": [
        { "text": "invocation of " },
        { "name": "Task.project" },
        { "text": " at execution time is unsupported." }
      ],
      "error": {
        "summary": "Task.project is unsupported"
      }
    },
    {
      "trace": [
        { "kind": "BuildLogic", "location": "build.gradle.kts", "line": 10 }
      ],
      "error": {
        "parts": [
          { "text": "registration of listener on " },
          { "name": "Gradle.buildFinished" },
          { "text": " is unsupported." }
        ]
      }
    }
  ]
}
// end-report-data
</script>
</body>
</html>"#;

        let findings = parse_config_cache_report_html(html).expect("parse HTML report");
        assert_eq!(findings.len(), 2);

        assert_eq!(findings[0].kind, ConfigCacheFindingKind::TaskProjectAccess);
        assert_eq!(findings[0].location.as_deref(), Some(":app:badTask"));
        assert_eq!(
            findings[0].message,
            "invocation of 'Task.project' at execution time is unsupported."
        );
        assert_eq!(findings[0].source, "report-html");

        assert_eq!(
            findings[1].kind,
            ConfigCacheFindingKind::BuildListenerUnsupported
        );
        assert_eq!(findings[1].location.as_deref(), Some("build.gradle.kts"));
        assert_eq!(
            findings[1].message,
            "registration of listener on 'Gradle.buildFinished' is unsupported."
        );
        assert_eq!(findings[1].source, "report-html");
    }

    #[test]
    fn standalone_json_report_and_inputs_parsing() {
        let json = r#"{
          "diagnostics": [
            {
              "trace": [{ "kind": "Project", "path": ":lib" }],
              "input": [
                { "text": "environment variable " },
                { "name": "HOME" }
              ]
            },
            {
              "trace": [{ "kind": "Task", "path": ":lib:customTask" }],
              "problem": [
                { "text": "cannot serialize object of type " },
                { "type": "org.gradle.api.Project" }
              ]
            }
          ]
        }"#;

        let findings =
            parse_config_cache_report_json(json, "report-json").expect("parse JSON report");
        assert_eq!(findings.len(), 1);
        assert_eq!(
            findings[0].kind,
            ConfigCacheFindingKind::UnserializableObject
        );
        assert_eq!(findings[0].location.as_deref(), Some(":lib:customTask"));
        assert_eq!(findings[0].source, "report-json");

        let inputs = parse_config_cache_report_inputs(json).expect("parse inputs");
        assert_eq!(inputs, vec!["environment variable 'HOME'".to_string()]);
    }

    #[test]
    fn clears_configuration_cache_dir_before_cold_run_and_discovers_reports() {
        let dir = make_project_dir();
        let cc_dir = dir.path().join(".gradle").join("configuration-cache");
        fs::create_dir_all(&cc_dir).expect("create .gradle/configuration-cache");
        let stale_marker = cc_dir.join("stale.bin");
        fs::write(&stale_marker, b"stale").expect("write stale cache file");

        let report_subdir = dir
            .path()
            .join("build")
            .join("reports")
            .join("configuration-cache")
            .join("abc123");
        fs::create_dir_all(&report_subdir).expect("create reports dir");
        let html_path = report_subdir.join("configuration-cache-report.html");
        fs::write(
            &html_path,
            "// begin-report-data\n{\"diagnostics\":[]}\n// end-report-data",
        )
        .expect("write clean html report");

        let cfg = VerifyConfigCacheConfig {
            project_dir: dir.path().to_path_buf(),
            problems_mode: ConfigCacheProblemsMode::Warn,
            clear_cache_before_cold_run: true,
            ..Default::default()
        };

        let mut call = 0usize;
        let report = verify_config_cache_with(&cfg, |inv| {
            call += 1;
            assert!(!stale_marker.exists());
            assert!(inv.args.contains(&"--configuration-cache".to_string()));
            assert!(inv
                .args
                .contains(&"--configuration-cache-problems=warn".to_string()));
            if call == 1 {
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :build\n1 actionable task: 1 executed\nConfiguration cache entry stored."
                        .to_string(),
                    stderr: String::new(),
                })
            } else {
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "Reusing configuration cache.".to_string(),
                    stderr: String::new(),
                })
            }
        })
        .expect("verify_config_cache_with should succeed");

        assert!(report.passed);
        assert_eq!(report.report_files.len(), 1);
        assert_eq!(
            discover_config_cache_reports(dir.path()),
            vec![html_path]
        );
    }

    fn two_run_report(
        cfg: &VerifyConfigCacheConfig,
        cold_stdout: &str,
        warm_stdout: &str,
    ) -> VerifyConfigCacheReport {
        let mut call = 0usize;
        verify_config_cache_with(cfg, |_| {
            call += 1;
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: if call == 1 { cold_stdout } else { warm_stdout }.to_string(),
                stderr: String::new(),
            })
        })
        .expect("verify_config_cache_with should succeed")
    }

    #[test]
    fn reported_problems_without_detail_report_fail_with_synthetic_finding() {
        let dir = make_project_dir();
        let cfg = VerifyConfigCacheConfig {
            project_dir: dir.path().to_path_buf(),
            ..Default::default()
        };
        let report = two_run_report(
            &cfg,
            "BUILD SUCCESSFUL in 1s\nConfiguration cache entry stored with 2 problems.",
            "Reusing configuration cache.\nBUILD SUCCESSFUL in 1s\nConfiguration cache entry reused.",
        );

        assert!(!report.passed, "reported problems must never pass: {report:?}");
        assert_eq!(report.cold_run.reported_problem_count, 2);
        assert!(report.warm_run.cache_reused);
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].kind, ConfigCacheFindingKind::OtherProblem);
        assert!(report.findings[0].message.contains(
            "Gradle reported 2 configuration cache problem(s) but no detail report was found"
        ));
        assert!(report.summary.contains("FAILED"));
        assert!(report
            .summary
            .contains("cold run reported 2 configuration cache problem(s)"));
        assert!(!report.summary.contains("0 problems"));
    }

    #[test]
    fn zero_reported_problems_store_then_reuse_passes() {
        let dir = make_project_dir();
        let cfg = VerifyConfigCacheConfig {
            project_dir: dir.path().to_path_buf(),
            ..Default::default()
        };
        let report = two_run_report(
            &cfg,
            "> Task :build\n1 actionable task: 1 executed\nConfiguration cache entry stored.",
            "Configuration cache entry reused.",
        );

        assert!(report.passed);
        assert_eq!(report.proof_mode, ConfigCacheProofMode::StoreThenReuse);
        assert!(report.findings.is_empty());
        assert!(report.summary.contains("PASSED"));
        assert!(report.summary.contains("cold run stored cache"));
        assert!(report
            .summary
            .contains("0 problem(s) reported in the cold run and 0 in the warm run"));
    }

    #[test]
    fn no_clear_cache_cold_reuse_is_labelled_reuse_only() {
        let dir = make_project_dir();
        let cfg = VerifyConfigCacheConfig {
            project_dir: dir.path().to_path_buf(),
            clear_cache_before_cold_run: false,
            ..Default::default()
        };
        let report = two_run_report(
            &cfg,
            "Reusing configuration cache.\n> Task :build\n1 actionable task: 1 executed\nConfiguration cache entry reused.",
            "Reusing configuration cache.\nConfiguration cache entry reused.",
        );

        assert!(report.passed);
        assert_eq!(report.proof_mode, ConfigCacheProofMode::ReuseOnly);
        assert!(report.summary.contains("reuse_only"));
        assert!(!report.summary.contains("cold run stored"));
        let json = serde_json::to_value(&report).expect("serialize report");
        assert_eq!(json["proofMode"], "reuse_only");
    }

    #[test]
    fn all_up_to_date_cold_run_is_inconclusive_with_execution_coverage_none() {
        let dir = make_project_dir();
        let cfg = VerifyConfigCacheConfig {
            project_dir: dir.path().to_path_buf(),
            ..Default::default()
        };
        let report = two_run_report(
            &cfg,
            "> Task :compileJava UP-TO-DATE\n> Task :jar UP-TO-DATE\nBUILD SUCCESSFUL in 1s\n2 actionable tasks: 2 up-to-date\nConfiguration cache entry stored.",
            "Reusing configuration cache.\nBUILD SUCCESSFUL in 1s\n2 actionable tasks: 2 up-to-date\nConfiguration cache entry reused.",
        );
        assert!(!report.passed);
        assert_eq!(report.execution_coverage, ExecutionCoverage::None);
        assert_eq!(report.executed_tasks, Some(0));
        assert_eq!(report.skipped_tasks, Some(2));
        assert_eq!(
            report.cold_run.skipped_task_paths,
            vec![":compileJava".to_string(), ":jar".to_string()]
        );
        assert!(report.summary.contains("INCONCLUSIVE"));
        assert!(report.summary.contains("executionCoverage=none"));
        assert!(report
            .summary
            .contains("2 skipped task(s) (:compileJava, :jar)"));
        assert!(report.summary.contains("--rerun-tasks"));
        assert!(!report.summary.contains("PASSED"));
        assert!(!report.summary.contains("FAILED"));
        assert!(report
            .remediations
            .iter()
            .any(|r| r.contains("--rerun-tasks")));
        let json = serde_json::to_value(&report).expect("serialize report");
        assert_eq!(json["passed"], false);
        assert_eq!(json["executionCoverage"], "none");
    }

    #[test]
    fn all_up_to_date_cold_run_with_failure_keeps_failed_summary() {
        let dir = make_project_dir();
        let cfg = VerifyConfigCacheConfig {
            project_dir: dir.path().to_path_buf(),
            ..Default::default()
        };
        let report = two_run_report(
            &cfg,
            "> Task :compileJava UP-TO-DATE\n1 actionable task: 1 up-to-date\nConfiguration cache entry stored.",
            "Calculating task graph as no cached configuration is available for tasks: build\nConfiguration cache entry stored.",
        );
        assert!(!report.passed);
        assert_eq!(report.execution_coverage, ExecutionCoverage::None);
        assert!(report.summary.starts_with("Configuration cache proof FAILED:"));
        assert!(!report.summary.contains("INCONCLUSIVE"));
    }

    #[test]
    fn partially_skipped_cold_run_names_unchecked_tasks() {
        let dir = make_project_dir();
        let cfg = VerifyConfigCacheConfig {
            project_dir: dir.path().to_path_buf(),
            ..Default::default()
        };
        let report = two_run_report(
            &cfg,
            "> Task :compileJava\n> Task :jar UP-TO-DATE\nBUILD SUCCESSFUL\n2 actionable tasks: 1 executed, 1 up-to-date\nConfiguration cache entry stored.",
            "Configuration cache entry reused.",
        );
        assert!(report.passed);
        assert_eq!(report.execution_coverage, ExecutionCoverage::Partial);
        assert_eq!(report.executed_tasks, Some(1));
        assert!(report.summary.contains("1 of 2 task(s) were skipped"));
        assert!(report.summary.contains(":jar"));
    }

    #[test]
    fn rerun_tasks_applies_to_cold_run_only_and_survives_a_key_change() {
        let dir = make_project_dir();
        let cfg = VerifyConfigCacheConfig {
            project_dir: dir.path().to_path_buf(),
            rerun_tasks: true,
            ..Default::default()
        };
        let mut call = 0usize;
        let report = verify_config_cache_with(&cfg, |inv| {
            call += 1;
            let rerun = inv.args.iter().any(|a| a == "--rerun-tasks");
            assert_eq!(rerun, call == 1, "--rerun-tasks only on the cold run (call {call})");
            let stdout = match call {
                1 => "> Task :jar\n1 actionable task: 1 executed\nConfiguration cache entry stored.",
                // `--rerun-tasks` was part of the key: the first warm run stores a new entry.
                2 => "Calculating task graph as no cached configuration is available for tasks: jar\n> Task :jar UP-TO-DATE\nConfiguration cache entry stored.",
                _ => "Reusing configuration cache.\nConfiguration cache entry reused.",
            };
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: stdout.to_string(),
                stderr: String::new(),
            })
        })
        .expect("verify_config_cache_with should succeed");
        assert_eq!(call, 3);
        assert!(report.passed, "{report:?}");
        assert!(report.rerun_changed_cache_key);
        assert_eq!(report.execution_coverage, ExecutionCoverage::Full);
        assert!(report.summary.contains("changed the configuration cache key"));
    }

    const BND_REPORT_HTML: &str = r#"<html><script>// begin-report-data
{"diagnostics":[{"trace":[{"kind":"Task","path":":jar","type":"org.gradle.api.tasks.bundling.Jar"}],"problem":[{"text":"invocation of "},{"name":"Task.project"},{"text":" at execution time is unsupported."}],"error":{"summary":[{"text":"at "},{"name":"aQute.bnd.gradle.BundleTaskExtension$BuildAction.lambda$execute$1(BundleTaskExtension.java:365)"}],"parts":[{"text":"org.gradle.api.InvalidUserCodeException: Invocation of 'Task.project' by task ':jar' at execution time is unsupported.\n"},{"internalText":"\tat org.gradle.internal.configuration.problems.DefaultProblemFactory$problem$1$build$diagnostics$1.get(DefaultProblemFactory.kt:89)\n"},{"text":""},{"text":"\tat aQute.bnd.gradle.BundleTaskExtension$BuildAction.lambda$execute$1(BundleTaskExtension.java:365)\n"},{"internalText":"\tat org.gradle.api.internal.AbstractTask$TaskActionWrapper.execute(AbstractTask.java:809)\n"}]},"documentationLink":"https://docs.gradle.org/8.10/userguide/configuration_cache.html#config_cache:requirements:use_project_during_execution"}],"totalProblemCount":1,"buildName":"disruptor","requestedTasks":"jar","cacheAction":"storing"}
// end-report-data</script></html>"#;

    fn write_report(dir: &Path, sub: &str, html: &str) -> PathBuf {
        let d = dir.join("build/reports/configuration-cache").join(sub);
        fs::create_dir_all(&d).expect("create report dir");
        let p = d.join("configuration-cache-report.html");
        fs::write(&p, html).expect("write report");
        p
    }

    #[test]
    fn third_party_plugin_problem_names_culprit_frame_and_plugin_remediation() {
        let dir = make_project_dir();
        let cfg = VerifyConfigCacheConfig {
            project_dir: dir.path().to_path_buf(),
            ..Default::default()
        };
        let project = dir.path().to_path_buf();
        let report = verify_config_cache_with(&cfg, |_| {
            write_report(&project, "k1/r1", BND_REPORT_HTML);
            Ok(GradleInvocationOutput {
                exit_code: 1,
                stdout: "> Task :jar\n\n1 problem was found storing the configuration cache.\n- Task `:jar` of type `org.gradle.api.tasks.bundling.Jar`: invocation of 'Task.project' at execution time is unsupported.\n\nSee the complete report at file:///x/configuration-cache-report.html\nConfiguration cache entry discarded with 1 problem.\nBUILD FAILED".to_string(),
                stderr: String::new(),
            })
        })
        .expect("verify_config_cache_with should return report");

        assert!(!report.passed);
        assert_eq!(report.findings.len(), 1, "{:?}", report.findings);
        let f = &report.findings[0];
        assert_eq!(f.kind, ConfigCacheFindingKind::TaskProjectAccess);
        assert_eq!(f.location.as_deref(), Some(":jar"));
        assert_eq!(f.source, "report-html");
        assert!(f
            .culprit_frame
            .as_deref()
            .is_some_and(|c| c.contains("aQute.bnd.gradle.BundleTaskExtension")));
        assert!(f.remediation.contains("plugin code outside this project's build scripts"));
        assert!(f.remediation.contains("notCompatibleWithConfigurationCache"));
        assert!(f.remediation.contains("task `:jar`"));
        assert!(!f.remediation.contains("Remove `Task.project`"));
    }

    #[test]
    fn stale_report_from_an_earlier_build_is_not_blamed() {
        let dir = make_project_dir();
        write_report(dir.path(), "old/old", BND_REPORT_HTML);
        let cfg = VerifyConfigCacheConfig {
            project_dir: dir.path().to_path_buf(),
            ..Default::default()
        };
        // A failing run that writes no report of its own must not pick up the stale one.
        let report = verify_config_cache_with(&cfg, |_| {
            Ok(GradleInvocationOutput {
                exit_code: 1,
                stdout: "BUILD FAILED".to_string(),
                stderr: String::new(),
            })
        })
        .expect("verify_config_cache_with should return report");
        assert!(!report.passed);
        assert!(
            report.findings.iter().all(|f| f.source != "report-html"),
            "stale report blamed: {:?}",
            report.findings
        );
    }

    #[test]
    fn project_script_frames_are_build_logic_and_plugin_classes_are_not() {
        assert!(is_project_build_logic_frame(
            "inject_eu6q5zmiwhw44mwmj698jlzck$_run_closure8$_closure26.doCall$original(/p/inject.gradle:76)"
        ));
        assert!(is_project_build_logic_frame("Build_gradle$1.execute(build.gradle.kts:12)"));
        assert!(!is_project_build_logic_frame(
            "aQute.bnd.gradle.BundleTaskExtension$BuildAction.lambda$execute$1(BundleTaskExtension.java:365)"
        ));
    }

    #[test]
    fn split_location_and_message_handles_gradle_8_9_backtick_bullets() {
        let (loc, msg) = split_location_and_message(
            "Task `:jar` of type `org.gradle.api.tasks.bundling.Jar`: invocation of 'Task.project' at execution time is unsupported.",
        );
        assert_eq!(loc.as_deref(), Some(":jar"));
        assert_eq!(
            msg,
            "invocation of 'Task.project' at execution time is unsupported."
        );

        let (loc2, msg2) = split_location_and_message(
            "Build file `build.gradle.kts`: line 12: registration of listener on 'Gradle.buildFinished' is unsupported.",
        );
        assert_eq!(loc2.as_deref(), Some("build.gradle.kts"));
        assert_eq!(
            msg2,
            "registration of listener on 'Gradle.buildFinished' is unsupported."
        );

        let (loc3, msg3) = split_location_and_message(
            "Task ':app:badTask' of type 'BadTask': invocation of 'Task.project' at execution time is unsupported.",
        );
        assert_eq!(loc3.as_deref(), Some(":app:badTask"));
        assert_eq!(
            msg3,
            "invocation of 'Task.project' at execution time is unsupported."
        );

        assert_eq!(
            extract_task_location("Task `:app:jar` is not compatible with the configuration cache").as_deref(),
            Some(":app:jar")
        );
    }

    #[test]
    fn fresh_report_paths_detects_same_mtime_content_change() {
        let dir = make_project_dir();
        let clean_same_len = "// begin-report-data\n{\"diagnostics\":[],\"tag\":\"aaaa\"}\n// end-report-data";
        let changed_same_len = "// begin-report-data\n{\"diagnostics\":[],\"tag\":\"bbbb\"}\n// end-report-data";
        assert_eq!(clean_same_len.len(), changed_same_len.len());

        let report_path = write_report(dir.path(), "k1/r1", clean_same_len);
        let original_mtime = fs::metadata(&report_path)
            .expect("metadata")
            .modified()
            .expect("mtime");

        let pre = snapshot_existing_reports(dir.path());
        let (_, fresh_before) = fresh_report_paths(dir.path(), &pre);
        assert!(fresh_before.is_empty());

        fs::write(&report_path, changed_same_len).expect("overwrite report");
        fs::File::options()
            .write(true)
            .open(&report_path)
            .expect("open report for set_modified")
            .set_modified(original_mtime)
            .expect("restore mtime");

        let (_, fresh_after) = fresh_report_paths(dir.path(), &pre);
        assert_eq!(fresh_after, vec![report_path.clone()]);

        // Also verify end-to-end through `verify_config_cache_with`: overwriting a pre-existing
        // report while preserving its exact mtime must still parse the updated findings.
        let pre_e2e = fs::metadata(&report_path)
            .expect("metadata")
            .modified()
            .expect("mtime");
        let project = dir.path().to_path_buf();
        let cfg = VerifyConfigCacheConfig {
            project_dir: project.clone(),
            ..Default::default()
        };
        let report = verify_config_cache_with(&cfg, |_| {
            let p = write_report(&project, "k1/r1", BND_REPORT_HTML);
            fs::File::options()
                .write(true)
                .open(&p)
                .expect("open report for set_modified")
                .set_modified(pre_e2e)
                .expect("restore mtime");
            Ok(GradleInvocationOutput {
                exit_code: 1,
                stdout: "1 problem was found storing the configuration cache.\nBUILD FAILED"
                    .to_string(),
                stderr: String::new(),
            })
        })
        .expect("verify_config_cache_with should succeed");

        assert!(
            report.findings.iter().any(|f| f.source == "report-html"),
            "same-mtime overwritten report should be parsed: {:?}",
            report.findings
        );
    }

    #[test]
    fn build_gradle_args_appends_no_daemon_and_console_plain_unless_overridden() {
        let default_cfg = VerifyConfigCacheConfig::default();
        let args = build_gradle_args(&default_cfg);
        assert!(args.contains(&"--configuration-cache".to_string()));
        assert!(args.contains(&"--no-daemon".to_string()));
        assert!(args.contains(&"--console=plain".to_string()));

        let custom_cfg = VerifyConfigCacheConfig {
            gradle_args: vec!["--daemon".to_string(), "--console=rich".to_string()],
            ..Default::default()
        };
        let custom_args = build_gradle_args(&custom_cfg);
        assert!(!custom_args.contains(&"--no-daemon".to_string()));
        assert!(!custom_args.contains(&"--console=plain".to_string()));
        assert!(custom_args.contains(&"--daemon".to_string()));
        assert!(custom_args.contains(&"--console=rich".to_string()));
    }

    #[test]
    fn cc01_nonzero_problem_count_on_intermediate_warm_run_is_never_lost_under_rerun_tasks() {
        let dir = make_project_dir();
        let cfg = VerifyConfigCacheConfig {
            project_dir: dir.path().to_path_buf(),
            tasks: vec!["jar".to_string()],
            problems_mode: ConfigCacheProblemsMode::Warn,
            clear_cache_before_cold_run: false,
            rerun_tasks: true,
            ..Default::default()
        };

        let mut call = 0usize;
        let report = verify_config_cache_with(&cfg, |_| {
            call += 1;
            let stdout = match call {
                1 => "> Task :jar\n1 actionable task: 1 executed\nConfiguration cache entry stored.",
                // Intermediate warm run reports 2 problems in summary count only (no stdout bullets)
                // while storing a new entry (e.g. warn mode). Must NOT be masked by a 3rd run.
                2 => "Calculating task graph as no cached configuration is available for tasks: jar\n> Task :jar UP-TO-DATE\n2 problems were found storing the configuration cache.\nConfiguration cache entry stored.",
                _ => "Reusing configuration cache.\nConfiguration cache entry reused.",
            };
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: stdout.to_string(),
                stderr: String::new(),
            })
        })
        .expect("verify_config_cache_with should succeed");

        assert_eq!(call, 2, "must not proceed to clean 3rd-run fallback when intermediate warm run reported problems");
        assert!(!report.passed, "nonzero problem count on warm run must fail verification: {report:?}");
        assert!(!report.rerun_changed_cache_key);
        assert_eq!(report.warm_run.reported_problem_count, 2);
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.source == "problem-count" && f.message.contains("2 configuration cache problem(s)")),
            "expected synthetic problem-count finding, got {:?}",
            report.findings
        );
    }

    #[test]
    fn i_stat_10_rejects_dry_run_flags_parses_dry_run_skipped_and_requires_execution_evidence() {
        let dir = make_project_dir();

        // 1. --dry-run and -m are rejected before Gradle runs.
        for (gradle_args, tasks) in [
            (vec!["--dry-run".to_string()], vec!["build".to_string()]),
            (vec!["-m".to_string()], vec!["build".to_string()]),
            (vec![], vec!["build".to_string(), "--dry-run".to_string()]),
            (vec![], vec!["build".to_string(), "-m".to_string()]),
        ] {
            let cfg = VerifyConfigCacheConfig {
                project_dir: dir.path().to_path_buf(),
                tasks,
                gradle_args,
                ..Default::default()
            };
            let err = verify_config_cache_with(&cfg, |_| {
                panic!("runner must not execute when --dry-run / -m is passed");
            })
            .unwrap_err();
            assert!(
                err.to_string().contains("--dry-run") || err.to_string().contains("-m"),
                "unexpected error: {err}"
            );
        }

        // 2. Dry-run SKIPPED task lines without `> Task ` prefix are parsed and fail to pass.
        let cfg = VerifyConfigCacheConfig {
            project_dir: dir.path().to_path_buf(),
            ..Default::default()
        };
        let dry_report = two_run_report(
            &cfg,
            ":compileJava SKIPPED\n:jar SKIPPED\nBUILD SUCCESSFUL\nConfiguration cache entry stored.",
            "Reusing configuration cache.\n:compileJava SKIPPED\n:jar SKIPPED\nConfiguration cache entry reused.",
        );
        assert!(!dry_report.passed);
        assert_eq!(dry_report.execution_coverage, ExecutionCoverage::None);
        assert_eq!(dry_report.executed_tasks, Some(0));
        assert_eq!(dry_report.skipped_tasks, Some(2));
        assert_eq!(
            dry_report.cold_run.skipped_task_paths,
            vec![":compileJava".to_string(), ":jar".to_string()]
        );
        assert!(dry_report.summary.contains("INCONCLUSIVE"));

        // 3. Absence of task execution evidence (e.g. --quiet / unknown execution coverage) never passes.
        let unknown_report = two_run_report(
            &cfg,
            "Configuration cache entry stored.",
            "Configuration cache entry reused.",
        );
        assert!(!unknown_report.passed);
        assert_eq!(unknown_report.execution_coverage, ExecutionCoverage::Unknown);
        assert_eq!(unknown_report.executed_tasks, None);
        assert!(unknown_report.summary.contains("INCONCLUSIVE"));
        assert!(unknown_report.summary.contains("executionCoverage=unknown"));
    }

    #[test]
    fn i_stat_13_recognizes_configuration_cache_entry_reused_with_problems() {
        let dir = make_project_dir();
        let cfg = VerifyConfigCacheConfig {
            project_dir: dir.path().to_path_buf(),
            problems_mode: ConfigCacheProblemsMode::Warn,
            ..Default::default()
        };

        // 1. Warm run reports "Configuration cache entry reused with 1 problem." -> must fail.
        let warm_prob_report = two_run_report(
            &cfg,
            "> Task :build\n1 actionable task: 1 executed\nConfiguration cache entry stored.",
            "Reusing configuration cache.\nConfiguration cache entry reused with 1 problem.",
        );
        assert!(!warm_prob_report.passed);
        assert!(warm_prob_report.warm_run.cache_reused);
        assert_eq!(warm_prob_report.warm_run.reported_problem_count, 1);
        assert!(warm_prob_report.findings.iter().any(|f| f
            .message
            .contains("1 configuration cache problem(s)")));

        // 2. Reuse-only cold run reporting "Configuration cache entry reused with 2 problems." -> must fail.
        let cold_reuse_cfg = VerifyConfigCacheConfig {
            project_dir: dir.path().to_path_buf(),
            problems_mode: ConfigCacheProblemsMode::Warn,
            clear_cache_before_cold_run: false,
            ..Default::default()
        };
        let cold_prob_report = two_run_report(
            &cold_reuse_cfg,
            "Reusing configuration cache.\n> Task :build\n1 actionable task: 1 executed\nConfiguration cache entry reused with 2 problems.",
            "Reusing configuration cache.\nConfiguration cache entry reused with 2 problems.",
        );
        assert!(!cold_prob_report.passed);
        assert_eq!(cold_prob_report.cold_run.reported_problem_count, 2);
        assert_eq!(
            parse_problem_count_line("Configuration cache entry reused with 1 problem."),
            Some(1)
        );
    }

    #[test]
    fn j_stat_08_strips_ansi_escapes_in_parse_config_cache_stdout() {
        let stdout = "\x1b[1m> Task :build\x1b[0m\n\
            1 actionable task: 1 executed\n\
            - Task \x1b[33m`:build`\x1b[0m of type `org.gradle.api.DefaultTask`: invocation of 'Task.project' at execution time is unsupported.\n\
            Configuration cache entry stored with \x1b[31m1\x1b[0m problem.\n";
        let (summary, findings) = parse_config_cache_stdout(stdout, "");
        assert!(summary.cache_stored);
        assert_eq!(summary.reported_problem_count, 1);
        assert_eq!(summary.executed_tasks, Some(1));
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].kind, ConfigCacheFindingKind::TaskProjectAccess);
        assert_eq!(findings[0].location.as_deref(), Some(":build"));

        // Summary-only ANSI-colored problem count must fail end-to-end verification.
        let dir = make_project_dir();
        let cfg = VerifyConfigCacheConfig {
            project_dir: dir.path().to_path_buf(),
            problems_mode: ConfigCacheProblemsMode::Warn,
            ..Default::default()
        };
        let report = two_run_report(
            &cfg,
            "\x1b[1m> Task :build\x1b[0m\n1 actionable task: 1 executed\nConfiguration cache entry stored with \x1b[31m1\x1b[0m problem.",
            "Reusing configuration cache.\nConfiguration cache entry reused with \x1b[31m1\x1b[0m problem.",
        );
        assert!(!report.passed);
        assert_eq!(report.cold_run.reported_problem_count, 1);
        assert_eq!(report.warm_run.reported_problem_count, 1);
        assert!(report
            .findings
            .iter()
            .any(|f| f.message.contains("1 configuration cache problem(s)")));
    }

    #[test]
    fn k_stat_07_cold_run_invalidation_is_informational_when_warm_run_reuses_cache() {
        let dir = make_project_dir();
        let cfg = VerifyConfigCacheConfig {
            project_dir: dir.path().to_path_buf(),
            clear_cache_before_cold_run: false,
            ..Default::default()
        };

        // 1. Legitimate cold-run invalidation (e.g. build.gradle edited before --no-clear-cache run)
        //    with clean store + warm reuse must PASS while retaining cold-run miss info.
        let report = two_run_report(
            &cfg,
            "Calculating task graph as configuration cache cannot be reused because file 'build.gradle' has changed.\n\
             > Task :compileJava\n\
             1 actionable task: 1 executed\n\
             Configuration cache entry stored.",
            "Reusing configuration cache.\n\
             > Task :compileJava UP-TO-DATE\n\
             Configuration cache entry reused.",
        );
        assert!(report.passed, "expected pass when warm run reuses newly stored cache: {report:?}");
        assert_eq!(report.proof_mode, ConfigCacheProofMode::StoreThenReuse);
        assert_eq!(
            report.cold_run.cache_miss_reason.as_deref(),
            Some("file 'build.gradle' has changed")
        );
        assert_eq!(report.warm_run.cache_miss_reason, None);
        assert!(report.findings.is_empty(), "{:?}", report.findings);
        assert!(report.undeclared_inputs.is_empty());
        assert!(report.remediations.is_empty());
        assert!(report.summary.contains("PASSED"), "{}", report.summary);
        assert!(
            report.summary.contains("file 'build.gradle' has changed"),
            "{}",
            report.summary
        );

        // 2. Cold-run invalidation alongside an actual cold-run CC problem still fails on the problem.
        let mut call = 0usize;
        let cold_problem_report = verify_config_cache_with(&cfg, |_| {
            call += 1;
            Ok(GradleInvocationOutput {
                exit_code: 1,
                stdout: "Calculating task graph as configuration cache cannot be reused because file 'build.gradle' has changed.\n\
                         1 problem was found storing the configuration cache.\n\
                         - Task `:app:badTask` of type `BadTask`: invocation of 'Task.project' at execution time is unsupported.\n\
                         Configuration cache entry discarded with 1 problem."
                    .to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(call, 1);
        assert!(!cold_problem_report.passed);
        assert_eq!(
            cold_problem_report.cold_run.cache_miss_reason.as_deref(),
            Some("file 'build.gradle' has changed")
        );
        assert_eq!(cold_problem_report.findings.len(), 1);
        assert_eq!(
            cold_problem_report.findings[0].kind,
            ConfigCacheFindingKind::TaskProjectAccess
        );

        // 3. Invalidation between cold and warm runs still fails and attributes the warm-run miss.
        let warm_miss_report = two_run_report(
            &cfg,
            "Calculating task graph as configuration cache cannot be reused because file 'build.gradle' has changed.\n\
             > Task :build\n\
             1 actionable task: 1 executed\n\
             Configuration cache entry stored.",
            "Calculating task graph as configuration cache cannot be reused because environment variable 'BUILD_STAMP' has changed.\n\
             Configuration cache entry stored.",
        );
        assert!(!warm_miss_report.passed);
        assert_eq!(
            warm_miss_report.cold_run.cache_miss_reason.as_deref(),
            Some("file 'build.gradle' has changed")
        );
        assert_eq!(
            warm_miss_report.warm_run.cache_miss_reason.as_deref(),
            Some("environment variable 'BUILD_STAMP' has changed")
        );
        assert_eq!(warm_miss_report.findings.len(), 1);
        assert_eq!(
            warm_miss_report.findings[0].kind,
            ConfigCacheFindingKind::UndeclaredEnvVar
        );
        assert_eq!(
            warm_miss_report.undeclared_inputs,
            vec!["BUILD_STAMP".to_string()]
        );
    }

    #[test]
    fn l_stat_05_anchors_cc_status_lines_and_rejects_contradictory_warm_evidence() {
        // 1. Substring mentions in task/diagnostic output must NOT satisfy cache_reused/stored/discarded.
        let spoofed_stdout = "\
            Expected message: Configuration cache entry reused.\n\
            Note: Reusing configuration cache. (mock)\n\
            Task output: Configuration cache entry discarded by test.\n\
            Log: 1 problem was found storing the configuration cache.\n\
            Configuration cache entry stored.\n";
        let (parsed, parsed_findings) = parse_config_cache_stdout(spoofed_stdout, "");
        assert!(parsed.cache_stored);
        assert!(!parsed.cache_reused);
        assert!(!parsed.cache_discarded);
        assert_eq!(parsed.reported_problem_count, 0);
        assert!(parsed_findings.is_empty());

        // 2. ANSI-wrapped real status lines are recognized after ANSI stripping + trimming.
        let ansi_stdout = "\
            \x1b[32m  Reusing configuration cache.  \x1b[0m\n\
            \x1b[1mConfiguration cache entry reused with \x1b[31m2\x1b[0m problems.\x1b[0m\n";
        let (ansi_summary, _) = parse_config_cache_stdout(ansi_stdout, "");
        assert!(ansi_summary.cache_reused);
        assert!(!ansi_summary.cache_stored);
        assert_eq!(ansi_summary.reported_problem_count, 2);

        // 3. End-to-end: a warm run storing a new entry while a task prints
        //    "Expected message: Configuration cache entry reused." must fail.
        let dir = make_project_dir();
        let cfg = VerifyConfigCacheConfig {
            project_dir: dir.path().to_path_buf(),
            ..Default::default()
        };
        let spoof_report = two_run_report(
            &cfg,
            "> Task :test\n1 actionable task: 1 executed\nConfiguration cache entry stored.",
            "> Task :test\nExpected message: Configuration cache entry reused.\nConfiguration cache entry stored.",
        );
        assert!(!spoof_report.passed);
        assert!(!spoof_report.warm_run.cache_reused);
        assert!(spoof_report.warm_run.cache_stored);
        assert!(spoof_report.summary.contains("FAILED"));

        // 4. End-to-end: contradictory `cache_reused && cache_stored` on warm run must never pass.
        let contradictory_report = two_run_report(
            &cfg,
            "> Task :build\n1 actionable task: 1 executed\nConfiguration cache entry stored.",
            "Reusing configuration cache.\n> Task :sub:task\nConfiguration cache entry stored.",
        );
        assert!(!contradictory_report.passed);
        assert!(contradictory_report.warm_run.cache_reused);
        assert!(contradictory_report.warm_run.cache_stored);
        assert_eq!(
            contradictory_report.proof_mode,
            ConfigCacheProofMode::NotEstablished
        );
        assert!(
            contradictory_report.summary.contains("INCONCLUSIVE"),
            "{}",
            contradictory_report.summary
        );
        assert!(!contradictory_report.remediations.is_empty());

        // 5. Contradictory warm status alongside an actual problem keeps FAILED summary with reason.
        let contradictory_with_problem = two_run_report(
            &cfg,
            "> Task :build\n1 actionable task: 1 executed\nConfiguration cache entry stored.",
            "Reusing configuration cache.\nConfiguration cache entry stored with 1 problem.",
        );
        assert!(!contradictory_with_problem.passed);
        assert!(
            contradictory_with_problem.summary.contains("FAILED"),
            "{}",
            contradictory_with_problem.summary
        );
        assert!(
            contradictory_with_problem.summary.contains("contradictory"),
            "{}",
            contradictory_with_problem.summary
        );
    }

    #[test]
    fn m_stat_09_null_or_empty_message_falls_back_to_description_and_error() {
        let json = r#"{
          "diagnostics": [
            {
              "trace": [{ "kind": "Task", "path": ":app:bad" }],
              "message": null,
              "description": "invocation of 'Task.project' at execution time is unsupported."
            },
            {
              "trace": [{ "kind": "BuildLogic", "location": "build.gradle.kts" }],
              "message": "",
              "description": [
                { "text": "read environment variable " },
                { "name": "CI_KEY" }
              ]
            },
            {
              "trace": [{ "kind": "BuildLogic", "location": "settings.gradle.kts" }],
              "message": "   \t\n  ",
              "description": "read system property 'custom.prop'"
            },
            {
              "trace": [{ "kind": "Task", "path": ":app:objEmpty" }],
              "message": { "text": "   " },
              "description": "registration of listener on 'Gradle.buildFinished' is unsupported."
            },
            {
              "trace": [{ "kind": "Task", "path": ":app:errFallback" }],
              "message": null,
              "description": "   ",
              "error": { "summary": "cannot serialize object of type 'org.gradle.api.Project'" }
            },
            {
              "trace": [{ "kind": "Task", "path": ":app:explicitWins" }],
              "message": "explicit message wins over description",
              "description": "should not override non-empty message"
            }
          ]
        }"#;

        let findings = parse_config_cache_report_json(json, "report-json").expect("parse JSON");
        assert_eq!(findings.len(), 6, "{findings:?}");

        assert_eq!(findings[0].location.as_deref(), Some(":app:bad"));
        assert_eq!(findings[0].kind, ConfigCacheFindingKind::TaskProjectAccess);
        assert_eq!(
            findings[0].message,
            "invocation of 'Task.project' at execution time is unsupported."
        );

        assert_eq!(findings[1].location.as_deref(), Some("build.gradle.kts"));
        assert_eq!(findings[1].kind, ConfigCacheFindingKind::UndeclaredEnvVar);
        assert_eq!(findings[1].input_name.as_deref(), Some("CI_KEY"));
        assert_eq!(
            findings[1].message,
            "read environment variable 'CI_KEY'"
        );

        assert_eq!(findings[2].location.as_deref(), Some("settings.gradle.kts"));
        assert_eq!(
            findings[2].kind,
            ConfigCacheFindingKind::UndeclaredSystemProperty
        );
        assert_eq!(findings[2].input_name.as_deref(), Some("custom.prop"));

        assert_eq!(findings[3].location.as_deref(), Some(":app:objEmpty"));
        assert_eq!(
            findings[3].kind,
            ConfigCacheFindingKind::BuildListenerUnsupported
        );

        assert_eq!(findings[4].location.as_deref(), Some(":app:errFallback"));
        assert_eq!(findings[4].kind, ConfigCacheFindingKind::UnserializableObject);

        assert_eq!(findings[5].location.as_deref(), Some(":app:explicitWins"));
        assert_eq!(
            findings[5].message,
            "explicit message wins over description"
        );
    }

    #[cfg(unix)]
    #[test]
    fn n_stat_01_rejects_symlinked_gradle_or_configuration_cache_outside_project() {
        use std::os::unix::fs::symlink;

        // 1. `.gradle` is a symlink pointing outside project_dir -> must fail and never delete target.
        let project = make_project_dir();
        let outside = tempfile::tempdir().expect("create outside tempdir");
        let outside_cc = outside.path().join("configuration-cache");
        fs::create_dir_all(&outside_cc).expect("create outside cc dir");
        let keep_file = outside_cc.join("keep.txt");
        fs::write(&keep_file, b"precious").expect("write keep file");

        symlink(outside.path(), project.path().join(".gradle"))
            .expect("create escaping .gradle symlink");

        let cfg = VerifyConfigCacheConfig {
            project_dir: project.path().to_path_buf(),
            clear_cache_before_cold_run: true,
            ..Default::default()
        };
        let err = verify_config_cache_with(&cfg, |_| {
            panic!("runner must not execute when .gradle symlink escapes project_dir");
        })
        .unwrap_err();
        assert!(
            err.to_string().contains("outside project_dir"),
            "unexpected error: {err}"
        );
        assert!(
            keep_file.is_file(),
            "external configuration-cache contents must remain untouched"
        );

        // 2. `.gradle` is a real directory, `.gradle/configuration-cache` is a symlink outside project_dir.
        let project2 = make_project_dir();
        fs::create_dir_all(project2.path().join(".gradle")).expect("create real .gradle dir");
        symlink(&outside_cc, project2.path().join(".gradle/configuration-cache"))
            .expect("create escaping configuration-cache symlink");
        let cfg2 = VerifyConfigCacheConfig {
            project_dir: project2.path().to_path_buf(),
            clear_cache_before_cold_run: true,
            ..Default::default()
        };
        let err2 = verify_config_cache_with(&cfg2, |_| {
            panic!("runner must not execute when configuration-cache symlink escapes project_dir");
        })
        .unwrap_err();
        assert!(
            err2.to_string().contains("outside project_dir"),
            "unexpected error: {err2}"
        );
        assert!(
            keep_file.is_file(),
            "external configuration-cache contents must remain untouched"
        );

        // 3. Dangling `.gradle` symlink is rejected rather than silently bypassed.
        let project3 = make_project_dir();
        symlink(
            outside.path().join("does-not-exist"),
            project3.path().join(".gradle"),
        )
        .expect("create dangling .gradle symlink");
        let cfg3 = VerifyConfigCacheConfig {
            project_dir: project3.path().to_path_buf(),
            clear_cache_before_cold_run: true,
            ..Default::default()
        };
        let err3 = verify_config_cache_with(&cfg3, |_| {
            panic!("runner must not execute when .gradle is a dangling symlink");
        })
        .unwrap_err();
        assert!(
            err3.to_string().contains("outside project_dir"),
            "unexpected error: {err3}"
        );

        // 4. `.gradle` symlink pointing to project_dir itself is rejected.
        let project4 = make_project_dir();
        fs::create_dir_all(project4.path().join("configuration-cache"))
            .expect("create root configuration-cache");
        symlink(project4.path(), project4.path().join(".gradle"))
            .expect("create self-referencing .gradle symlink");
        let cfg4 = VerifyConfigCacheConfig {
            project_dir: project4.path().to_path_buf(),
            clear_cache_before_cold_run: true,
            ..Default::default()
        };
        let err4 = verify_config_cache_with(&cfg4, |_| {
            panic!("runner must not execute when .gradle symlinks to project_dir root");
        })
        .unwrap_err();
        assert!(
            err4.to_string().contains("outside project_dir"),
            "unexpected error: {err4}"
        );
        assert!(project4.path().join("configuration-cache").is_dir());

        // 5. Internal symlink `.gradle/configuration-cache -> ../kept-target` removes only the symlink.
        let project5 = make_project_dir();
        let internal_target = project5.path().join("kept-target");
        fs::create_dir_all(&internal_target).expect("create internal target");
        let internal_file = internal_target.join("preserved.txt");
        fs::write(&internal_file, b"ok").expect("write preserved file");
        fs::create_dir_all(project5.path().join(".gradle")).expect("create .gradle");
        symlink(
            &internal_target,
            project5.path().join(".gradle/configuration-cache"),
        )
        .expect("create internal configuration-cache symlink");
        clear_configuration_cache_dir(project5.path()).expect("internal symlink clears safely");
        assert!(
            fs::symlink_metadata(project5.path().join(".gradle/configuration-cache")).is_err(),
            "internal symlink itself should be unlinked"
        );
        assert!(
            internal_file.is_file(),
            "internal symlink target contents must not be deleted"
        );
    }

    #[cfg(unix)]
    #[test]
    fn p_stat_01_rejects_internal_symlinked_dot_gradle_directory() {
        use std::os::unix::fs::symlink;

        // Relative `.gradle -> src/main/resources` pointing inside project_dir must be rejected
        // and must never delete `src/main/resources/configuration-cache/`.
        let project = make_project_dir();
        let target_cc = project.path().join("src/main/resources/configuration-cache");
        fs::create_dir_all(&target_cc).expect("create target configuration-cache dir");
        let keep_file = target_cc.join("keep.txt");
        fs::write(&keep_file, b"precious").expect("write keep file");

        symlink(Path::new("src/main/resources"), project.path().join(".gradle"))
            .expect("create internal .gradle symlink");

        let cfg = VerifyConfigCacheConfig {
            project_dir: project.path().to_path_buf(),
            clear_cache_before_cold_run: true,
            ..Default::default()
        };
        let err = verify_config_cache_with(&cfg, |_| {
            panic!("runner must not execute when .gradle is an internal symlink");
        })
        .unwrap_err();
        assert!(
            err.to_string().contains("is a symlink"),
            "unexpected error: {err}"
        );
        assert!(
            target_cc.is_dir(),
            "src/main/resources/configuration-cache directory must remain untouched"
        );
        assert!(
            keep_file.is_file(),
            "src/main/resources/configuration-cache contents must remain untouched"
        );

        let direct_err = clear_configuration_cache_dir(project.path()).unwrap_err();
        assert!(
            direct_err.to_string().contains("is a symlink"),
            "unexpected direct error: {direct_err}"
        );
        assert!(
            keep_file.is_file(),
            "direct clear_configuration_cache_dir call must not delete target contents"
        );
    }

    #[test]
    fn o_stat_01_rejects_project_dir_overrides_before_clearing_cache_and_strips_args() {
        let project = make_project_dir();
        let other = make_project_dir();
        let other_str = other.path().to_string_lossy().into_owned();

        let cache_dir = project.path().join(".gradle/configuration-cache");
        fs::create_dir_all(&cache_dir).expect("create configuration-cache dir");
        let cache_entry = cache_dir.join("entry.bin");
        fs::write(&cache_entry, b"keep-me").expect("write cache entry");

        let override_cases = [
            (
                vec!["-p".to_string(), other_str.clone()],
                vec!["build".to_string()],
                "-p",
            ),
            (
                vec![format!("-p{other_str}")],
                vec!["build".to_string()],
                "-p",
            ),
            (
                vec!["--project-dir".to_string(), other_str.clone()],
                vec!["build".to_string()],
                "--project-dir",
            ),
            (
                vec![format!("--project-dir={other_str}")],
                vec!["build".to_string()],
                "--project-dir=",
            ),
            (
                Vec::new(),
                vec!["build".to_string(), "-p".to_string(), other_str.clone()],
                "-p",
            ),
            (
                Vec::new(),
                vec!["build".to_string(), format!("-p{other_str}")],
                "-p",
            ),
            (
                Vec::new(),
                vec![
                    "build".to_string(),
                    "--project-dir".to_string(),
                    other_str.clone(),
                ],
                "--project-dir",
            ),
            (
                Vec::new(),
                vec!["build".to_string(), format!("--project-dir={other_str}")],
                "--project-dir=",
            ),
        ];

        for (gradle_args, tasks, expected_substr) in override_cases {
            let cfg = VerifyConfigCacheConfig {
                project_dir: project.path().to_path_buf(),
                tasks: tasks.clone(),
                gradle_args: gradle_args.clone(),
                clear_cache_before_cold_run: true,
                ..Default::default()
            };
            let err = verify_config_cache_with(&cfg, |_| {
                panic!("runner must not execute when project-dir override is present");
            })
            .unwrap_err();
            assert!(
                err.to_string().contains(expected_substr),
                "unexpected error: {err}"
            );
            assert!(
                cache_entry.is_file(),
                "cfg.project_dir configuration cache must not be cleared when override flag is rejected"
            );

            // Defense in depth: `build_gradle_args` strips `-p` / `--project-dir` and their path args.
            let built = build_gradle_args(&cfg);
            assert!(
                !built.iter().any(|a| a == "-p"
                    || a.starts_with("-p")
                    || a == "--project-dir"
                    || a.starts_with("--project-dir=")
                    || a == &other_str),
                "built config-cache args leaked project-dir override: {built:?}"
            );
        }

        // Benign flags (`-P...`, `--parallel`, `--project-cache-dir`) are preserved.
        let benign_cfg = VerifyConfigCacheConfig {
            project_dir: project.path().to_path_buf(),
            tasks: vec!["build".to_string()],
            gradle_args: vec![
                "-Pfoo=bar".to_string(),
                "--parallel".to_string(),
                "--project-cache-dir".to_string(),
                "/tmp/cache".to_string(),
            ],
            ..Default::default()
        };
        let built_benign = build_gradle_args(&benign_cfg);
        assert!(built_benign.contains(&"-Pfoo=bar".to_string()), "{built_benign:?}");
        assert!(built_benign.contains(&"--parallel".to_string()), "{built_benign:?}");
        assert!(
            built_benign.contains(&"--project-cache-dir".to_string()),
            "{built_benign:?}"
        );
        assert!(built_benign.contains(&"/tmp/cache".to_string()), "{built_benign:?}");
    }

    #[test]
    fn ad_stat_10_requires_unambiguous_successful_warm_reuse_for_store_then_reuse() {
        let dir = make_project_dir();
        let cfg = VerifyConfigCacheConfig {
            project_dir: dir.path().to_path_buf(),
            ..Default::default()
        };

        // 1. Cold run stores cleanly, warm run misses and stores again -> NotEstablished.
        let warm_miss = two_run_report(
            &cfg,
            "> Task :build\n1 actionable task: 1 executed\nConfiguration cache entry stored.",
            "Calculating task graph as no cached configuration is available for tasks: build\nConfiguration cache entry stored.",
        );
        assert!(!warm_miss.passed);
        assert_eq!(warm_miss.proof_mode, ConfigCacheProofMode::NotEstablished);

        // 2. Cold run stores cleanly, warm run exits non-zero even after printing reuse -> NotEstablished.
        let mut call = 0usize;
        let warm_failed_exit = verify_config_cache_with(&cfg, |_| {
            call += 1;
            if call == 1 {
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :build\n1 actionable task: 1 executed\nConfiguration cache entry stored.".to_string(),
                    stderr: String::new(),
                })
            } else {
                Ok(GradleInvocationOutput {
                    exit_code: 1,
                    stdout: "Reusing configuration cache.\nConfiguration cache entry reused.\nBUILD FAILED".to_string(),
                    stderr: String::new(),
                })
            }
        })
        .unwrap();
        assert!(!warm_failed_exit.passed);
        assert_eq!(
            warm_failed_exit.proof_mode,
            ConfigCacheProofMode::NotEstablished
        );

        // 3. Cold run stores cleanly, warm run discards cache -> NotEstablished.
        let warm_discarded = two_run_report(
            &cfg,
            "> Task :build\n1 actionable task: 1 executed\nConfiguration cache entry stored.",
            "Reusing configuration cache.\nConfiguration cache entry discarded with 1 problem.",
        );
        assert!(!warm_discarded.passed);
        assert_eq!(
            warm_discarded.proof_mode,
            ConfigCacheProofMode::NotEstablished
        );

        // 4. Cold run stores cleanly, warm run reuses WITH problems -> NotEstablished.
        let warm_with_problem = two_run_report(
            &cfg,
            "> Task :build\n1 actionable task: 1 executed\nConfiguration cache entry stored.",
            "Reusing configuration cache.\nConfiguration cache entry reused with 1 problem.",
        );
        assert!(!warm_with_problem.passed);
        assert_eq!(
            warm_with_problem.proof_mode,
            ConfigCacheProofMode::NotEstablished
        );

        // 5. Cold run stores cleanly, warm run prints no reuse/store evidence -> NotEstablished.
        let warm_silent = two_run_report(
            &cfg,
            "> Task :build\n1 actionable task: 1 executed\nConfiguration cache entry stored.",
            "> Task :build UP-TO-DATE\nBUILD SUCCESSFUL",
        );
        assert!(!warm_silent.passed);
        assert_eq!(
            warm_silent.proof_mode,
            ConfigCacheProofMode::NotEstablished
        );
    }

    #[test]
    fn ae_stat_01_cold_contradictory_status_and_warm_miss_never_pass_with_not_established() {
        let dir = make_project_dir();
        let cfg = VerifyConfigCacheConfig {
            project_dir: dir.path().to_path_buf(),
            ..Default::default()
        };

        // 1. Cold run reports contradictory `cache_stored && cache_reused` while warm run reuses
        // cleanly -> `proof_mode` is `NotEstablished` and `passed` MUST be `false`.
        let cold_contradictory = two_run_report(
            &cfg,
            "Reusing configuration cache.\n> Task :compileJava\n1 actionable task: 1 executed\nConfiguration cache entry stored.",
            "Reusing configuration cache.\n> Task :compileJava UP-TO-DATE\nConfiguration cache entry reused.",
        );
        assert!(!cold_contradictory.passed, "{cold_contradictory:?}");
        assert_eq!(
            cold_contradictory.proof_mode,
            ConfigCacheProofMode::NotEstablished
        );
        assert!(cold_contradictory.cold_run.cache_stored);
        assert!(cold_contradictory.cold_run.cache_reused);
        assert!(
            cold_contradictory.summary.contains("INCONCLUSIVE")
                && cold_contradictory.summary.contains("cold run"),
            "{}",
            cold_contradictory.summary
        );
        assert!(!cold_contradictory.remediations.is_empty());

        // 2. Cold contradictory alongside warm problem reports FAILED with explicit cold reason.
        let cold_contradictory_with_problem = two_run_report(
            &cfg,
            "Reusing configuration cache.\n> Task :compileJava\n1 actionable task: 1 executed\nConfiguration cache entry stored.",
            "Reusing configuration cache.\nConfiguration cache entry reused with 1 problem.",
        );
        assert!(!cold_contradictory_with_problem.passed);
        assert_eq!(
            cold_contradictory_with_problem.proof_mode,
            ConfigCacheProofMode::NotEstablished
        );
        assert!(
            cold_contradictory_with_problem.summary.contains("FAILED"),
            "{}",
            cold_contradictory_with_problem.summary
        );
        assert!(
            cold_contradictory_with_problem
                .summary
                .contains("cold run reported contradictory"),
            "{}",
            cold_contradictory_with_problem.summary
        );

        // 3. Warm run reporting cache_reused alongside a benign-text miss reason without findings
        // cannot pass while proof_mode == NotEstablished.
        let warm_reused_with_miss = two_run_report(
            &cfg,
            "> Task :compileJava\n1 actionable task: 1 executed\nConfiguration cache entry stored.",
            "Calculating task graph as configuration cache cannot be reused because an unknown reason changed.\nConfiguration cache entry reused.",
        );
        assert!(!warm_reused_with_miss.passed);
        assert_eq!(
            warm_reused_with_miss.proof_mode,
            ConfigCacheProofMode::NotEstablished
        );
        assert!(
            warm_reused_with_miss
                .summary
                .contains("warm run reported a cache miss"),
            "{}",
            warm_reused_with_miss.summary
        );
    }

    #[test]
    fn ae_stat_02_rerun_tasks_retry_requires_unambiguous_store_and_preserves_discarded_and_contradictory() {
        let dir = make_project_dir();
        let cfg = VerifyConfigCacheConfig {
            project_dir: dir.path().to_path_buf(),
            tasks: vec!["jar".to_string()],
            clear_cache_before_cold_run: false,
            rerun_tasks: true,
            ..Default::default()
        };

        // 1. Intermediate warm run stores AND discards (`cache_stored && cache_discarded`):
        // must NOT retry a 3rd warm run, and must preserve `cache_discarded`.
        let mut calls = 0usize;
        let warm_discarded = verify_config_cache_with(&cfg, |_| {
            calls += 1;
            let stdout = match calls {
                1 => "> Task :jar\n1 actionable task: 1 executed\nConfiguration cache entry stored.",
                2 => "Calculating task graph as no cached configuration is available for tasks: jar\nConfiguration cache entry stored.\nConfiguration cache entry discarded.",
                _ => "Reusing configuration cache.\nConfiguration cache entry reused.",
            };
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: stdout.to_string(),
                stderr: String::new(),
            })
        })
        .expect("verify_config_cache_with should succeed");
        assert_eq!(
            calls, 2,
            "cache_discarded intermediate warm run must not trigger 3rd retry"
        );
        assert!(!warm_discarded.passed);
        assert!(!warm_discarded.rerun_changed_cache_key);
        assert!(warm_discarded.warm_run.cache_discarded);
        assert_eq!(
            warm_discarded.proof_mode,
            ConfigCacheProofMode::NotEstablished
        );

        // 2. Cold run exits non-zero while printing contradictory `stored` + `discarded`:
        // must NOT run warm run and must preserve cold `cache_discarded`.
        let mut cold_calls = 0usize;
        let cold_ambiguous_fail = verify_config_cache_with(&cfg, |_| {
            cold_calls += 1;
            Ok(GradleInvocationOutput {
                exit_code: 1,
                stdout: "Configuration cache entry stored.\nConfiguration cache entry discarded."
                    .to_string(),
                stderr: String::new(),
            })
        })
        .expect("verify_config_cache_with should succeed");
        assert_eq!(
            cold_calls, 1,
            "failed cold run with cache_discarded must not trigger warm run"
        );
        assert!(!cold_ambiguous_fail.passed);
        assert!(cold_ambiguous_fail.cold_run.cache_discarded);
        assert_eq!(
            cold_ambiguous_fail.proof_mode,
            ConfigCacheProofMode::NotEstablished
        );

        // 3. Cold run exits non-zero while printing contradictory `stored` + `reused`:
        // must NOT run warm run and must preserve contradictory cold flags.
        let mut cold_contra_calls = 0usize;
        let cold_contra_fail = verify_config_cache_with(&cfg, |_| {
            cold_contra_calls += 1;
            Ok(GradleInvocationOutput {
                exit_code: 1,
                stdout: "Reusing configuration cache.\nConfiguration cache entry stored."
                    .to_string(),
                stderr: String::new(),
            })
        })
        .expect("verify_config_cache_with should succeed");
        assert_eq!(
            cold_contra_calls, 1,
            "failed cold run with contradictory store+reuse must not trigger warm run"
        );
        assert!(!cold_contra_fail.passed);
        assert!(cold_contra_fail.cold_run.cache_stored);
        assert!(cold_contra_fail.cold_run.cache_reused);
        assert_eq!(
            cold_contra_fail.proof_mode,
            ConfigCacheProofMode::NotEstablished
        );
    }

    #[test]
    fn af_stat_03_cold_reuse_with_miss_reason_is_rejected_while_store_then_reuse_passes() {
        let dir = make_project_dir();
        let cfg = VerifyConfigCacheConfig {
            project_dir: dir.path().to_path_buf(),
            clear_cache_before_cold_run: false,
            ..Default::default()
        };

        // 1. Cold run reports both cache reuse AND a cache miss reason -> ReuseOnly must NOT pass.
        let ambiguous_cold = two_run_report(
            &cfg,
            "Calculating task graph as configuration cache cannot be reused because file 'build.gradle' has changed.\n\
             > Task :compileJava\n\
             1 actionable task: 1 executed\n\
             Reusing configuration cache.\n\
             Configuration cache entry reused.",
            "Reusing configuration cache.\n\
             > Task :compileJava UP-TO-DATE\n\
             Configuration cache entry reused.",
        );
        assert!(!ambiguous_cold.passed, "{ambiguous_cold:?}");
        assert_eq!(
            ambiguous_cold.proof_mode,
            ConfigCacheProofMode::NotEstablished
        );
        assert!(
            ambiguous_cold
                .summary
                .contains("cold run reported a cache miss"),
            "{}",
            ambiguous_cold.summary
        );

        // 2. Legitimate cold invalidation followed by unambiguous store + warm reuse still passes as StoreThenReuse.
        let valid_store_after_miss = two_run_report(
            &cfg,
            "Calculating task graph as configuration cache cannot be reused because file 'build.gradle' has changed.\n\
             > Task :compileJava\n\
             1 actionable task: 1 executed\n\
             Configuration cache entry stored.",
            "Reusing configuration cache.\n\
             > Task :compileJava UP-TO-DATE\n\
             Configuration cache entry reused.",
        );
        assert!(valid_store_after_miss.passed, "{valid_store_after_miss:?}");
        assert_eq!(
            valid_store_after_miss.proof_mode,
            ConfigCacheProofMode::StoreThenReuse
        );
    }

    #[test]
    fn ag_stat_05_non_cc_bullets_outside_problem_section_do_not_false_fail() {
        // 1. Benign status/changelog bullets outside a CC problem section must NOT trigger findings.
        let benign_stdout = "\
> Task :compileJava
- Task ':compileJava' completed successfully
- Task ':compileJava': completed successfully
* Task ':test' completed in 120ms
- Configuration cache enabled
- External process exited with status 0
* Build file 'build.gradle': processed sources without issue
- Plugin 'custom': applied defaults cleanly
1 actionable task: 1 executed
Configuration cache entry stored.
";
        let (summary, findings) = parse_config_cache_stdout(benign_stdout, "");
        assert!(summary.cache_stored);
        assert!(
            findings.is_empty(),
            "benign bullets outside CC problems section must not produce findings: {findings:?}"
        );

        let dir = make_project_dir();
        let cfg = VerifyConfigCacheConfig {
            project_dir: dir.path().to_path_buf(),
            ..Default::default()
        };
        let report = two_run_report(
            &cfg,
            benign_stdout,
            "Reusing configuration cache.\n- Task ':compileJava' skipped from cache\nConfiguration cache entry reused.",
        );
        assert!(
            report.passed,
            "benign bullets outside CC problem section must not fail verification: {report:?}"
        );
        assert!(report.findings.is_empty(), "{:?}", report.findings);

        // 2. Real CC-specific diagnostic bullets outside an explicit header ARE still captured.
        let real_outside_stdout = "\
> Task :jar
- Task `:jar` of type `org.gradle.api.tasks.bundling.Jar`: invocation of 'Task.project' at execution time is unsupported.
- Build file 'build.gradle': line 12: cannot serialize object of type 'org.gradle.api.Project'.
* registration of listener on 'Gradle.buildFinished' is unsupported.
";
        let (_, real_findings) = parse_config_cache_stdout(real_outside_stdout, "");
        assert_eq!(real_findings.len(), 3, "{real_findings:?}");
        assert_eq!(real_findings[0].kind, ConfigCacheFindingKind::TaskProjectAccess);
        assert_eq!(real_findings[0].location.as_deref(), Some(":jar"));
        assert_eq!(real_findings[1].kind, ConfigCacheFindingKind::UnserializableObject);
        assert_eq!(real_findings[1].location.as_deref(), Some("build.gradle"));
        assert_eq!(real_findings[2].kind, ConfigCacheFindingKind::BuildListenerUnsupported);

        // 3. Any bullet inside a recognized CC problems section is still parsed unconditionally.
        let in_section_stdout = "\
1 problem was found storing the configuration cache.
- Build file 'build.gradle': custom plugin diagnostic inside section.
";
        let (_, section_findings) = parse_config_cache_stdout(in_section_stdout, "");
        assert_eq!(section_findings.len(), 1, "{section_findings:?}");
        assert_eq!(section_findings[0].location.as_deref(), Some("build.gradle"));
    }

    #[test]
    fn ah_stat_02_positive_total_problem_count_with_empty_diagnostics_fails_and_synthesizes_finding() {
        // 1. Direct JSON/HTML report parsing with empty `diagnostics` and positive `totalProblemCount`
        //    must synthesize a finding.
        let json_empty = r#"{"diagnostics":[],"totalProblemCount":3,"cacheAction":"storing"}"#;
        let json_findings = parse_config_cache_report_json(json_empty, "report-json")
            .expect("parse empty-diagnostics JSON report");
        assert_eq!(json_findings.len(), 1, "{json_findings:?}");
        assert_eq!(json_findings[0].kind, ConfigCacheFindingKind::OtherProblem);
        assert!(json_findings[0].message.contains("3 problem(s)"));

        // Benign input-only diagnostics with positive `totalProblemCount` also synthesize a finding.
        let json_benign_only = r#"{
            "diagnostics": [{"input": [{"text": "system property "}, {"name": "os.name"}]}],
            "totalProblemCount": 1
        }"#;
        let benign_findings = parse_config_cache_report_json(json_benign_only, "report-json")
            .expect("parse benign-only JSON report");
        assert_eq!(benign_findings.len(), 1, "{benign_findings:?}");
        assert!(benign_findings[0].message.contains("1 problem(s)"));

        // Zero `totalProblemCount` with empty diagnostics produces no findings.
        let clean_json = r#"{"diagnostics":[],"totalProblemCount":0}"#;
        assert!(
            parse_config_cache_report_json(clean_json, "report-json")
                .unwrap()
                .is_empty()
        );

        // 2. End-to-end `verify_config_cache_with`: stdout reports no problem count, while cold run
        //    writes a CC JSON report with `diagnostics: []` and `totalProblemCount: 2` -> must NOT pass!
        let dir = make_project_dir();
        let cfg = VerifyConfigCacheConfig {
            project_dir: dir.path().to_path_buf(),
            problems_mode: ConfigCacheProblemsMode::Warn,
            ..Default::default()
        };
        let mut call = 0usize;
        let report = verify_config_cache_with(&cfg, |inv| {
            call += 1;
            if call == 1 {
                let report_dir = inv
                    .work_dir
                    .join("build/reports/configuration-cache/k1/r1");
                fs::create_dir_all(&report_dir)?;
                fs::write(
                    report_dir.join("report.json"),
                    r#"{"diagnostics":[],"totalProblemCount":2,"cacheAction":"storing"}"#,
                )?;
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :build\n1 actionable task: 1 executed\nConfiguration cache entry stored.".to_string(),
                    stderr: String::new(),
                })
            } else {
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "Reusing configuration cache.\n> Task :build UP-TO-DATE\nConfiguration cache entry reused.".to_string(),
                    stderr: String::new(),
                })
            }
        })
        .expect("verify_config_cache_with should succeed");

        assert!(!report.passed, "positive totalProblemCount in CC report must prevent passing: {report:?}");
        assert_eq!(report.proof_mode, ConfigCacheProofMode::NotEstablished);
        assert_eq!(report.cold_run.reported_problem_count, 2);
        assert!(!report.findings.is_empty(), "expected synthetic finding for totalProblemCount=2");
        assert!(report
            .findings
            .iter()
            .any(|f| f.message.contains("2 problem(s)") || f.message.contains("2 configuration cache problem(s)")));

        // 3. Also test HTML report with `totalProblemCount` > 0 and empty `diagnostics` written during warm run.
        let dir_html = make_project_dir();
        let cfg_html = VerifyConfigCacheConfig {
            project_dir: dir_html.path().to_path_buf(),
            problems_mode: ConfigCacheProblemsMode::Warn,
            ..Default::default()
        };
        let mut html_call = 0usize;
        let html_report = verify_config_cache_with(&cfg_html, |inv| {
            html_call += 1;
            if html_call == 1 {
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :build\n1 actionable task: 1 executed\nConfiguration cache entry stored.".to_string(),
                    stderr: String::new(),
                })
            } else {
                write_report(
                    &inv.work_dir,
                    "k2/r2",
                    "// begin-report-data\n{\"diagnostics\":[],\"totalProblemCount\":1,\"cacheAction\":\"reusing\"}\n// end-report-data",
                );
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "Reusing configuration cache.\n> Task :build UP-TO-DATE\nConfiguration cache entry reused.".to_string(),
                    stderr: String::new(),
                })
            }
        })
        .expect("verify_config_cache_with should succeed");

        assert!(!html_report.passed, "{html_report:?}");
        assert_eq!(html_report.proof_mode, ConfigCacheProofMode::NotEstablished);
        assert_eq!(html_report.warm_run.reported_problem_count, 1);
        assert!(!html_report.findings.is_empty());
    }
}
