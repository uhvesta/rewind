//! Automated 2-run Gradle Configuration Cache proof and diagnostic parser.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use walkdir::WalkDir;

use crate::verify_cache::{run_gradlew_command, GradleInvocation, GradleInvocationOutput};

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
}

impl Default for VerifyConfigCacheConfig {
    fn default() -> Self {
        Self {
            project_dir: PathBuf::from("."),
            tasks: default_tasks(),
            gradle_args: Vec::new(),
            problems_mode: ConfigCacheProblemsMode::Fail,
            clear_cache_before_cold_run: true,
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
    /// Neither a store nor a reuse was observed in the cold run.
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
    let mut summary = ConfigCacheRunSummary::default();
    let mut findings = Vec::new();
    let mut in_problems_section = false;

    for raw_line in stdout.lines().chain(stderr.lines()) {
        let line = raw_line.trim();
        if line.is_empty() {
            in_problems_section = false;
            continue;
        }

        if line.contains("Configuration cache entry stored") {
            summary.cache_stored = true;
        }
        if line.contains("Reusing configuration cache.")
            || line.contains("Configuration cache entry reused")
        {
            summary.cache_reused = true;
        }
        if line.contains("Configuration cache entry discarded") {
            summary.cache_discarded = true;
        }

        if let Some(count) = parse_problem_count_line(line) {
            summary.reported_problem_count = summary.reported_problem_count.max(count);
            if line.contains("problem") && line.contains("found") {
                in_problems_section = true;
            }
            continue;
        }

        if line.starts_with("See the complete report at ") || line.starts_with("> Task ") {
            in_problems_section = false;
            continue;
        }

        if let Some(reason) = extract_cache_miss_reason(line) {
            summary.cache_miss_reason = Some(reason.clone());
            let (kind, input_name) = classify_cache_miss_reason(&reason);
            let remediation = remediation_for_finding(kind, None, input_name.as_deref());
            findings.push(ConfigCacheFinding {
                kind,
                location: None,
                input_name,
                message: line.to_string(),
                remediation,
                source: "stdout".to_string(),
            });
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
            });
        }
    }

    dedup_findings(&mut findings);
    (summary, findings)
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
    let root: Value = serde_json::from_str(json_text)
        .with_context(|| format!("failed to parse configuration-cache JSON ({source_label})"))?;

    let mut findings = Vec::new();
    let entries = collect_diagnostic_entries(&root);

    for entry in entries {
        let has_problem = entry
            .get("problem")
            .is_some_and(|v| !v.is_null() && !flatten_message_value(v).is_empty());
        let has_error = entry
            .get("error")
            .is_some_and(|v| !v.is_null() && !extract_error_message(v).is_empty());
        let has_explicit_message = entry
            .get("message")
            .is_some_and(|v| !v.is_null() && !flatten_message_value(v).is_empty())
            || entry
                .get("description")
                .is_some_and(|v| !v.is_null() && !flatten_message_value(v).is_empty());
        let flagged_problem = entry
            .get("isProblem")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if !has_problem && !has_error && !has_explicit_message && !flagged_problem {
            continue;
        }

        let location = extract_location_from_diagnostic(entry);

        let message = if has_problem {
            flatten_message_value(&entry["problem"])
        } else if has_explicit_message {
            entry
                .get("message")
                .or_else(|| entry.get("description"))
                .map(flatten_message_value)
                .unwrap_or_default()
        } else {
            extract_error_message(&entry["error"])
        };

        if message.is_empty() {
            continue;
        }

        let (kind, mut input_name) = classify_problem_text(&message);
        if input_name.is_none() {
            if let Some(input_val) = entry.get("input") {
                let input_text = flatten_message_value(input_val);
                if !input_text.is_empty() {
                    input_name = extract_first_single_quoted(&input_text);
                }
            }
        }

        let remediation =
            remediation_for_finding(kind, location.as_deref(), input_name.as_deref());
        findings.push(ConfigCacheFinding {
            kind,
            location,
            input_name,
            message,
            remediation,
            source: source_label.to_string(),
        });
    }

    dedup_findings(&mut findings);
    Ok(findings)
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
    const BEGIN_MARKER: &str = "// begin-report-data";
    const END_MARKER: &str = "// end-report-data";

    if let Some(begin_idx) = html.find(BEGIN_MARKER) {
        let after_begin = &html[begin_idx + BEGIN_MARKER.len()..];
        let end_idx = after_begin
            .find(END_MARKER)
            .context("configuration-cache HTML report missing '// end-report-data' marker")?;
        let json_payload = after_begin[..end_idx].trim().trim_end_matches(';').trim();
        return parse_config_cache_report_json(json_payload, "report-html");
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
        return parse_config_cache_report_json(json_payload, "report-html");
    }

    bail!(
        "configuration-cache HTML report missing '// begin-report-data' marker or Gradle 9 diagnostics script block"
    );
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

    if cfg.clear_cache_before_cold_run {
        let cc_dir = cfg.project_dir.join(".gradle").join("configuration-cache");
        if cc_dir.exists() {
            fs::remove_dir_all(&cc_dir).with_context(|| {
                format!(
                    "failed to clear configuration-cache directory '{}'",
                    cc_dir.display()
                )
            })?;
        }
    }

    let pre_existing_reports: std::collections::BTreeMap<PathBuf, Option<std::time::SystemTime>> =
        discover_config_cache_reports(&cfg.project_dir)
            .into_iter()
            .map(|p| {
                let mtime = fs::metadata(&p).and_then(|m| m.modified()).ok();
                (p, mtime)
            })
            .collect();

    let args = build_gradle_args(cfg);

    // Run 1: Cold run (populate configuration cache).
    let cold_out = runner(&GradleInvocation {
        work_dir: cfg.project_dir.clone(),
        args: args.clone(),
    })?;
    let (mut cold_run, cold_findings) =
        parse_config_cache_stdout(&cold_out.stdout, &cold_out.stderr);
    cold_run.label = "cold".to_string();
    cold_run.args = args.clone();
    cold_run.exit_code = cold_out.exit_code;

    // Run 2: Warm run (verify configuration cache reuse).
    let (warm_run, warm_findings) = if cold_run.exit_code == 0 || cold_run.cache_stored {
        let warm_out = runner(&GradleInvocation {
            work_dir: cfg.project_dir.clone(),
            args: args.clone(),
        })?;
        let (mut parsed_warm, parsed_findings) =
            parse_config_cache_stdout(&warm_out.stdout, &warm_out.stderr);
        parsed_warm.label = "warm".to_string();
        parsed_warm.args = args;
        parsed_warm.exit_code = warm_out.exit_code;
        (parsed_warm, parsed_findings)
    } else {
        (
            ConfigCacheRunSummary {
                label: "warm".to_string(),
                args,
                exit_code: cold_run.exit_code,
                cache_stored: false,
                cache_reused: false,
                cache_discarded: false,
                cache_miss_reason: Some(
                    "Cold run failed to store configuration cache entry".to_string(),
                ),
                reported_problem_count: 0,
            },
            Vec::new(),
        )
    };

    let mut findings = cold_findings;
    findings.extend(warm_findings);

    let all_report_paths = discover_config_cache_reports(&cfg.project_dir);
    let fresh_report_paths: Vec<PathBuf> = all_report_paths
        .iter()
        .filter(|p| match pre_existing_reports.get(*p) {
            None => true,
            Some(old_mtime) => {
                let new_mtime = fs::metadata(p).and_then(|m| m.modified()).ok();
                new_mtime != *old_mtime
            }
        })
        .cloned()
        .collect();
    let clean_pass_both_runs = cold_run.exit_code == 0
        && warm_run.exit_code == 0
        && cold_run.reported_problem_count == 0
        && warm_run.reported_problem_count == 0
        && findings.is_empty();
    let reported_paths = if !fresh_report_paths.is_empty() {
        &fresh_report_paths
    } else {
        &all_report_paths
    };
    let report_files: Vec<String> = reported_paths
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();

    let paths_to_parse: &[PathBuf] = if !fresh_report_paths.is_empty() {
        &fresh_report_paths
    } else if clean_pass_both_runs && !pre_existing_reports.is_empty() {
        // Do not fail a clean pass because of stale reports left from earlier runs.
        &[]
    } else {
        &all_report_paths
    };

    for path in paths_to_parse {
        let Ok(content) = fs::read_to_string(path) else {
            continue;
        };
        let is_html = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("html"));
        let parsed = if is_html {
            parse_config_cache_report_html(&content)
        } else {
            parse_config_cache_report_json(&content, "report-json")
        };
        if let Ok(items) = parsed {
            findings.extend(items);
        }
    }

    dedup_findings(&mut findings);

    // Gradle printed a non-zero problem count but neither stdout nor any report file gave
    // details: never let that become a clean pass. Record a synthetic finding that explains it.
    let reported_problems = cold_run
        .reported_problem_count
        .max(warm_run.reported_problem_count);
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

    let incompatible_tasks: Vec<String> = incompatible_task_set.into_iter().collect();
    let undeclared_inputs: Vec<String> = undeclared_input_set.into_iter().collect();
    let remediations: Vec<String> = remediation_set.into_iter().collect();

    let passed = cold_run.exit_code == 0
        && (cold_run.cache_stored || cold_run.cache_reused)
        && !cold_run.cache_discarded
        && warm_run.exit_code == 0
        && warm_run.cache_reused
        && !warm_run.cache_discarded
        && cold_run.reported_problem_count == 0
        && warm_run.reported_problem_count == 0
        && findings.is_empty();

    let proof_mode = if cold_run.cache_stored {
        ConfigCacheProofMode::StoreThenReuse
    } else if cold_run.cache_reused {
        ConfigCacheProofMode::ReuseOnly
    } else {
        ConfigCacheProofMode::NotEstablished
    };

    let summary = build_summary(
        passed,
        proof_mode,
        &cfg.tasks,
        &cold_run,
        &warm_run,
        &findings,
        &incompatible_tasks,
        &undeclared_inputs,
    );

    Ok(VerifyConfigCacheReport {
        passed,
        proof_mode,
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
    let mut args = cfg.tasks.clone();
    if !cfg
        .gradle_args
        .iter()
        .any(|arg| arg == "--configuration-cache")
    {
        args.push("--configuration-cache".to_string());
    }
    if cfg.problems_mode == ConfigCacheProblemsMode::Warn
        && !cfg
            .gradle_args
            .iter()
            .any(|arg| arg.starts_with("--configuration-cache-problems"))
    {
        args.push("--configuration-cache-problems=warn".to_string());
    }
    args.extend(cfg.gradle_args.iter().cloned());
    args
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

    format!("Configuration cache proof FAILED: {}.", reasons.join("; "))
}

fn parse_problem_count_line(line: &str) -> Option<usize> {
    let lower = line.to_ascii_lowercase();
    if !(lower.contains("problem")
        && (lower.contains("storing the configuration cache")
            || lower.contains("reusing the configuration cache")
            || lower.contains("configuration cache entry discarded")
            || lower.contains("configuration cache entry stored")))
    {
        return None;
    }

    let tokens: Vec<&str> = line.split_whitespace().collect();
    for window in tokens.windows(2) {
        let word = window[1].trim_end_matches(['.', ',', ':']);
        if word.eq_ignore_ascii_case("problem") || word.eq_ignore_ascii_case("problems") {
            if let Ok(n) = window[0].parse::<usize>() {
                return Some(n);
            }
        }
    }
    None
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

fn looks_like_cc_problem_bullet(body: &str) -> bool {
    let known_prefixes = [
        "Task '",
        "Build file '",
        "Settings file '",
        "Init script '",
        "Script '",
        "Plugin class '",
        "Plugin '",
        "Project '",
        "Class '",
        "Unknown location:",
        "Gradle runtime:",
    ];
    if known_prefixes.iter().any(|p| body.starts_with(p)) {
        return true;
    }
    let lower = body.to_ascii_lowercase();
    lower.contains("at execution time is unsupported")
        || lower.contains("cannot serialize object")
        || lower.contains("registration of listener")
        || lower.contains("configuration cache")
        || lower.contains("external process")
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
    }
}

fn split_location_and_message(body: &str) -> (Option<String>, String) {
    let location = extract_location_from_bullet(body);

    let after_quote_idx = if body.starts_with("Unknown location:") {
        Some("Unknown location:".len())
    } else if body.starts_with("Gradle runtime:") {
        Some("Gradle runtime:".len())
    } else if let Some(first_quote) = body.find('\'') {
        body[first_quote + 1..]
            .find('\'')
            .map(|rel| first_quote + 1 + rel + 1)
    } else {
        None
    };

    let message_slice = if let Some(idx) = after_quote_idx {
        if let Some(colon_rel) = body[idx..].find(": ") {
            let mut rest = body[idx + colon_rel + 2..].trim();
            if let Some(after_line) = strip_line_prefix(rest) {
                rest = after_line;
            }
            rest
        } else if body.starts_with("Unknown location:") || body.starts_with("Gradle runtime:") {
            body[idx..].trim()
        } else {
            body.trim()
        }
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
            if let Some(quoted) = extract_first_single_quoted(rest) {
                return Some(quoted);
            }
        }
    }
    extract_task_location(body)
}

fn extract_task_location(text: &str) -> Option<String> {
    let idx = text.find("Task '")?;
    extract_first_single_quoted(&text[idx..])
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

fn collect_diagnostic_entries<'a>(root: &'a Value) -> Vec<&'a Value> {
    let mut out = Vec::new();
    if let Some(arr) = root.as_array() {
        out.extend(arr.iter());
        return out;
    }
    if let Some(arr) = root.get("diagnostics").and_then(Value::as_array) {
        out.extend(arr.iter());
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
                text.to_string()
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

fn extract_first_single_quoted(text: &str) -> Option<String> {
    let start = text.find('\'')?;
    let rest = &text[start + 1..];
    let end = rest.find('\'')?;
    let inner = rest[..end].trim();
    if inner.is_empty() {
        None
    } else {
        Some(inner.to_string())
    }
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
                    stdout: "Configuration cache entry stored.".to_string(),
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
                    stdout: "Configuration cache entry stored.".to_string(),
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
                    stdout: "Configuration cache entry stored.".to_string(),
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
            "Configuration cache entry stored.",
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
            "Reusing configuration cache.\nConfiguration cache entry reused.",
            "Reusing configuration cache.\nConfiguration cache entry reused.",
        );

        assert!(report.passed);
        assert_eq!(report.proof_mode, ConfigCacheProofMode::ReuseOnly);
        assert!(report.summary.contains("reuse_only"));
        assert!(!report.summary.contains("cold run stored"));
        let json = serde_json::to_value(&report).expect("serialize report");
        assert_eq!(json["proofMode"], "reuse_only");
    }
}
