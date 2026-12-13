//! Maven multi-module discovery, SHA-256-cached classpath resolution,
//! Surefire/Failsafe XML test report parsing, and idempotent always-on
//! `.mvn/extensions.xml` + `.mvn/jvm.config` installation.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashSet, VecDeque};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

pub const DEFAULT_MAVEN_EXTENSION_GROUP_ID: &str = "dev.rewind";
pub const DEFAULT_MAVEN_EXTENSION_ARTIFACT_ID: &str = "rewind-maven-extension";
pub const DEFAULT_MAVEN_EXTENSION_VERSION: &str = "0.1.0";
pub const DEFAULT_MAVEN_PROFILE_TIER: &str = "tier0";

const REWIND_EXT_BEGIN: &str = "<!-- rewind:always-on:begin -->";
const REWIND_EXT_END: &str = "<!-- rewind:always-on:end -->";
const REWIND_JVM_ALWAYS_ON_PREFIX: &str = "-Drewind.maven.alwaysOn=";
const REWIND_JVM_PROFILE_PREFIX: &str = "-Drewind.profile=";
const REWIND_JVM_AGENT_JAR_PREFIX: &str = "-Drewind.agentJar=";

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MavenModule {
    pub module_dir: PathBuf,
    pub pom_path: PathBuf,
    pub relative_path: String,
    pub group_id: Option<String>,
    pub artifact_id: Option<String>,
    pub version: Option<String>,
    pub packaging: String,
    pub pom_sha256: String,
    pub modules: Vec<String>,
    pub main_classes_dir: PathBuf,
    pub test_classes_dir: PathBuf,
    pub surefire_reports_dir: PathBuf,
    pub failsafe_reports_dir: PathBuf,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MavenClasspathInvocation {
    pub work_dir: PathBuf,
    pub executable: PathBuf,
    pub args: Vec<String>,
    pub output_file: PathBuf,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MavenCommandOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MavenClasspathCacheEntry {
    pub cache_key: String,
    pub pom_sha256: String,
    pub scope: String,
    pub module_relative_path: String,
    pub entries: Vec<String>,
    pub classpath: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MavenClasspathResult {
    pub cache_hit: bool,
    pub cache_key: String,
    pub cache_file: PathBuf,
    pub entries: Vec<String>,
    pub classpath: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MavenTestCaseResult {
    pub class_name: String,
    pub name: String,
    pub duration_secs: f64,
    pub status: String,
    pub failure_type: Option<String>,
    pub failure_message: Option<String>,
    pub failure_detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MavenTestSuiteReport {
    pub suite_name: String,
    pub source_file: Option<String>,
    pub tests: usize,
    pub failures: usize,
    pub errors: usize,
    pub skipped: usize,
    pub duration_secs: f64,
    pub cases: Vec<MavenTestCaseResult>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MavenTestRunSummary {
    pub suites: Vec<MavenTestSuiteReport>,
    pub total_tests: usize,
    pub passed: usize,
    pub failed: usize,
    pub errors: usize,
    pub skipped: usize,
    pub failing_cases: Vec<MavenTestCaseResult>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MavenInstallConfig {
    pub project_dir: PathBuf,
    pub extension_group_id: String,
    pub extension_artifact_id: String,
    pub extension_version: String,
    pub agent_jar: Option<PathBuf>,
    pub profile_tier: String,
    pub always_on: bool,
    /// Local Maven repository to resolve the extension from; `None` detects the one Maven would use
    /// (see [`maven_local_repository`]).
    #[serde(default)]
    pub local_repository: Option<PathBuf>,
}

impl Default for MavenInstallConfig {
    fn default() -> Self {
        Self {
            project_dir: PathBuf::from("."),
            extension_group_id: DEFAULT_MAVEN_EXTENSION_GROUP_ID.to_string(),
            extension_artifact_id: DEFAULT_MAVEN_EXTENSION_ARTIFACT_ID.to_string(),
            extension_version: DEFAULT_MAVEN_EXTENSION_VERSION.to_string(),
            agent_jar: None,
            profile_tier: DEFAULT_MAVEN_PROFILE_TIER.to_string(),
            always_on: true,
            local_repository: None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MavenInstallStatus {
    pub installed: bool,
    pub extensions_xml_configured: bool,
    pub jvm_config_configured: bool,
    pub profile_tier: Option<String>,
    pub extension_version: Option<String>,
    pub extensions_xml_path: PathBuf,
    pub jvm_config_path: PathBuf,
    /// Whether the configured extension jar exists in the local Maven repository. `installed`
    /// only says the files are configured; Maven fails to start when this is false.
    #[serde(default)]
    pub resolvable: bool,
    /// Jar path checked in the local repository for the configured (or default) version.
    #[serde(default)]
    pub extension_artifact_path: Option<PathBuf>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MavenInstallResult {
    pub action: String,
    pub status: MavenInstallStatus,
    pub modified_files: Vec<PathBuf>,
}

/// Discover the root Maven module and all declared `<modules>` recursively in deterministic BFS order.
pub fn discover_maven_modules(project_dir: &Path) -> Result<Vec<MavenModule>> {
    let root_pom = project_dir.join("pom.xml");
    if !root_pom.is_file() {
        bail!("no pom.xml found in {}", project_dir.display());
    }

    let mut visited: HashSet<PathBuf> = HashSet::new();
    let mut queue: VecDeque<(PathBuf, String, Option<String>, Option<String>)> = VecDeque::new();
    queue.push_back((project_dir.to_path_buf(), ".".to_string(), None, None));

    let mut discovered = Vec::new();

    while let Some((module_dir, relative_path, inherited_group, inherited_version)) =
        queue.pop_front()
    {
        let canonical_dir = fs::canonicalize(&module_dir).unwrap_or_else(|_| module_dir.clone());
        if !visited.insert(canonical_dir) {
            continue;
        }

        let pom_path = module_dir.join("pom.xml");
        if !pom_path.is_file() {
            bail!(
                "declared Maven module '{}' is missing {}",
                relative_path,
                pom_path.display()
            );
        }

        let pom_bytes = fs::read(&pom_path)
            .with_context(|| format!("failed to read {}", pom_path.display()))?;
        let pom_sha256 = sha256_hex(&pom_bytes);
        let pom_xml = String::from_utf8_lossy(&pom_bytes);
        let meta = parse_pom_metadata(&pom_xml);

        let group_id = meta.group_id.or(inherited_group);
        let version = meta.version.or(inherited_version);

        for sub in &meta.modules {
            let sub_dir = module_dir.join(sub);
            let sub_rel = join_relative_module_path(&relative_path, sub);
            queue.push_back((sub_dir, sub_rel, group_id.clone(), version.clone()));
        }

        discovered.push(MavenModule {
            pom_path,
            relative_path,
            group_id,
            artifact_id: meta.artifact_id,
            version,
            packaging: meta.packaging.unwrap_or_else(|| "jar".to_string()),
            pom_sha256,
            modules: meta.modules,
            main_classes_dir: module_dir.join("target").join("classes"),
            test_classes_dir: module_dir.join("target").join("test-classes"),
            surefire_reports_dir: module_dir.join("target").join("surefire-reports"),
            failsafe_reports_dir: module_dir.join("target").join("failsafe-reports"),
            module_dir,
        });
    }

    Ok(discovered)
}

/// Resolve the Maven wrapper (`mvnw` / `mvnw.cmd`) in `project_dir`, falling back to `mvn`.
pub fn resolve_maven_executable(project_dir: &Path) -> PathBuf {
    if cfg!(windows) {
        let mvnw_cmd = project_dir.join("mvnw.cmd");
        if mvnw_cmd.is_file() {
            return mvnw_cmd;
        }
    }
    let mvnw = project_dir.join("mvnw");
    if mvnw.is_file() {
        return mvnw;
    }
    PathBuf::from("mvn")
}

/// Compute the deterministic SHA-256 cache key for a module's Maven classpath.
pub fn compute_maven_classpath_cache_key(
    project_dir: &Path,
    module: &MavenModule,
    scope: &str,
) -> Result<String> {
    let module_pom_sha = read_pom_sha256_or_fallback(&module.pom_path, &module.pom_sha256)?;
    let root_pom = project_dir.join("pom.xml");

    let mut hasher = Sha256::new();
    hasher.update(b"rewind-maven-classpath-v1\0");

    if root_pom.is_file() {
        let root_canon = fs::canonicalize(&root_pom).unwrap_or_else(|_| root_pom.clone());
        let mod_canon =
            fs::canonicalize(&module.pom_path).unwrap_or_else(|_| module.pom_path.clone());
        if root_canon != mod_canon {
            let root_bytes = fs::read(&root_pom)
                .with_context(|| format!("failed to read root pom {}", root_pom.display()))?;
            hasher.update(sha256_hex(&root_bytes).as_bytes());
            hasher.update(b"\0");
        }
    }

    hasher.update(module_pom_sha.as_bytes());
    hasher.update(b"\0");
    hasher.update(module.relative_path.as_bytes());
    hasher.update(b"\0");
    hasher.update(scope.as_bytes());

    Ok(hex::encode(hasher.finalize()))
}

/// Resolve a Maven module's classpath with a SHA-256 disk cache and an injectable runner.
pub fn resolve_maven_classpath_with<F>(
    project_dir: &Path,
    module: &MavenModule,
    scope: &str,
    runner: F,
) -> Result<MavenClasspathResult>
where
    F: FnOnce(&MavenClasspathInvocation) -> Result<MavenCommandOutput>,
{
    let current_pom_sha = read_pom_sha256_or_fallback(&module.pom_path, &module.pom_sha256)?;
    let cache_key = compute_maven_classpath_cache_key(project_dir, module, scope)?;
    let cache_dir = project_dir
        .join(".rewind-rt")
        .join("cache")
        .join("maven-classpath");
    let cache_file = cache_dir.join(format!("{cache_key}.json"));

    if cache_file.is_file() {
        if let Ok(raw) = fs::read_to_string(&cache_file) {
            if let Ok(entry) = serde_json::from_str::<MavenClasspathCacheEntry>(&raw) {
                if entry.cache_key == cache_key
                    && entry.pom_sha256 == current_pom_sha
                    && entry.scope == scope
                    && entry.module_relative_path == module.relative_path
                {
                    return Ok(MavenClasspathResult {
                        cache_hit: true,
                        cache_key,
                        cache_file,
                        entries: entry.entries,
                        classpath: entry.classpath,
                    });
                }
            }
        }
    }

    fs::create_dir_all(&cache_dir)
        .with_context(|| format!("failed to create classpath cache dir {}", cache_dir.display()))?;

    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_out = cache_dir.join(format!("{cache_key}.cp.{pid}.{seq}.tmp"));

    let root_pom = project_dir.join("pom.xml");
    let is_submodule =
        module.relative_path != "." && !module.relative_path.is_empty() && root_pom.is_file();
    let args = if is_submodule {
        vec![
            "-f".to_string(),
            root_pom.display().to_string(),
            "-pl".to_string(),
            module.relative_path.clone(),
            "-am".to_string(),
            "dependency:build-classpath".to_string(),
            format!("-DincludeScope={scope}"),
            format!("-Dmdep.outputFile={}", tmp_out.display()),
            "-q".to_string(),
        ]
    } else {
        vec![
            "-f".to_string(),
            module.pom_path.display().to_string(),
            "dependency:build-classpath".to_string(),
            format!("-DincludeScope={scope}"),
            format!("-Dmdep.outputFile={}", tmp_out.display()),
            "-q".to_string(),
        ]
    };

    let invocation = MavenClasspathInvocation {
        work_dir: project_dir.to_path_buf(),
        executable: resolve_maven_executable(project_dir),
        args,
        output_file: tmp_out.clone(),
    };

    let output = match runner(&invocation) {
        Ok(out) => out,
        Err(err) => {
            let _ = fs::remove_file(&tmp_out);
            return Err(err);
        }
    };

    let raw_cp = if tmp_out.is_file() {
        fs::read_to_string(&tmp_out).unwrap_or_default()
    } else {
        String::new()
    };
    let _ = fs::remove_file(&tmp_out);

    if output.exit_code != 0 {
        bail!(
            "mvn dependency:build-classpath failed with exit code {}: {}",
            output.exit_code,
            output.stderr.trim()
        );
    }

    let cp_source = if raw_cp.trim().is_empty() {
        output.stdout.as_str()
    } else {
        raw_cp.as_str()
    };

    let mut entries = Vec::new();
    let mut seen = HashSet::new();

    if scope.eq_ignore_ascii_case("test") {
        push_unique_entry(&mut entries, &mut seen, module.test_classes_dir.display().to_string());
    }
    push_unique_entry(&mut entries, &mut seen, module.main_classes_dir.display().to_string());

    for path in std::env::split_paths(cp_source.trim()) {
        let text = path.to_string_lossy().trim().to_string();
        if !text.is_empty() {
            push_unique_entry(&mut entries, &mut seen, text);
        }
    }

    let path_sep = if cfg!(windows) { ";" } else { ":" };
    let classpath = entries.join(path_sep);

    let entry = MavenClasspathCacheEntry {
        cache_key: cache_key.clone(),
        pom_sha256: current_pom_sha,
        scope: scope.to_string(),
        module_relative_path: module.relative_path.clone(),
        entries: entries.clone(),
        classpath: classpath.clone(),
    };

    let cache_json = serde_json::to_string_pretty(&entry)
        .context("failed to serialize MavenClasspathCacheEntry")?;
    let tmp_cache = cache_dir.join(format!("{cache_key}.json.{pid}.{seq}.tmp"));
    fs::write(&tmp_cache, format!("{cache_json}\n"))
        .with_context(|| format!("failed to write temp cache file {}", tmp_cache.display()))?;
    fs::rename(&tmp_cache, &cache_file)
        .with_context(|| format!("failed to commit cache file {}", cache_file.display()))?;

    Ok(MavenClasspathResult {
        cache_hit: false,
        cache_key,
        cache_file,
        entries,
        classpath,
    })
}

/// Resolve a Maven module's classpath using the real Maven executable.
pub fn resolve_maven_classpath(
    project_dir: &Path,
    module: &MavenModule,
    scope: &str,
) -> Result<MavenClasspathResult> {
    resolve_maven_classpath_with(project_dir, module, scope, |inv| {
        let output = Command::new(&inv.executable)
            .args(&inv.args)
            .current_dir(&inv.work_dir)
            .output()
            .with_context(|| format!("failed to spawn {}", inv.executable.display()))?;

        Ok(MavenCommandOutput {
            exit_code: output.status.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    })
}

/// Parse a Surefire or Failsafe `TEST-*.xml` report into a `MavenTestSuiteReport`.
pub fn parse_surefire_xml(xml: &str, source_file: Option<&str>) -> Result<MavenTestSuiteReport> {
    let mut cursor = XmlCursor::new(xml);

    let (suite_attrs, suite_self_closing) = loop {
        match cursor.next_token() {
            Some(XmlToken::Open {
                name,
                attrs,
                self_closing,
            }) if local_tag_name(&name) == "testsuite" => {
                break (attrs, self_closing);
            }
            Some(_) => continue,
            None => bail!("Surefire XML does not contain a <testsuite> element"),
        }
    };

    let suite_name = find_attr(&suite_attrs, "name")
        .or_else(|| source_file.map(str::to_string))
        .unwrap_or_else(|| "unknown".to_string());
    let attr_tests = find_attr(&suite_attrs, "tests").and_then(|v| v.parse::<usize>().ok());
    let attr_failures = find_attr(&suite_attrs, "failures").and_then(|v| v.parse::<usize>().ok());
    let attr_errors = find_attr(&suite_attrs, "errors").and_then(|v| v.parse::<usize>().ok());
    let attr_skipped = find_attr(&suite_attrs, "skipped").and_then(|v| v.parse::<usize>().ok());
    let duration_secs = find_attr(&suite_attrs, "time")
        .and_then(|v| v.replace(',', "").parse::<f64>().ok())
        .unwrap_or(0.0);

    let mut cases = Vec::new();

    if !suite_self_closing {
        while let Some(token) = cursor.next_token() {
            match token {
                XmlToken::Close(name) if local_tag_name(&name) == "testsuite" => break,
                XmlToken::Open {
                    name,
                    attrs,
                    self_closing,
                } => {
                    let local = local_tag_name(&name);
                    if local == "testcase" {
                        let case = parse_testcase(&mut cursor, &attrs, self_closing);
                        cases.push(case);
                    } else if !self_closing {
                        skip_element(&mut cursor, local);
                    }
                }
                _ => {}
            }
        }
    }

    let counted_failures = cases.iter().filter(|c| c.status == "failed").count();
    let counted_errors = cases.iter().filter(|c| c.status == "error").count();
    let counted_skipped = cases.iter().filter(|c| c.status == "skipped").count();

    Ok(MavenTestSuiteReport {
        suite_name,
        source_file: source_file.map(str::to_string),
        tests: attr_tests.unwrap_or(cases.len()),
        failures: attr_failures.unwrap_or(counted_failures),
        errors: attr_errors.unwrap_or(counted_errors),
        skipped: attr_skipped.unwrap_or(counted_skipped),
        duration_secs,
        cases,
    })
}

/// Collect and aggregate all Surefire and Failsafe `TEST-*.xml` reports for a Maven module.
pub fn collect_maven_test_reports(module: &MavenModule) -> Result<MavenTestRunSummary> {
    let mut report_files = Vec::new();
    for dir in [&module.surefire_reports_dir, &module.failsafe_reports_dir] {
        if !dir.is_dir() {
            continue;
        }
        for entry in fs::read_dir(dir)
            .with_context(|| format!("failed to read report dir {}", dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            if path.is_file() {
                if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                    if name.starts_with("TEST-") && name.ends_with(".xml") {
                        report_files.push(path);
                    }
                }
            }
        }
    }

    report_files.sort();

    let mut summary = MavenTestRunSummary::default();
    for path in report_files {
        let xml = fs::read_to_string(&path)
            .with_context(|| format!("failed to read Surefire XML {}", path.display()))?;
        let path_str = path.display().to_string();
        let suite = parse_surefire_xml(&xml, Some(&path_str))?;

        summary.total_tests += suite.tests;
        summary.failed += suite.failures;
        summary.errors += suite.errors;
        summary.skipped += suite.skipped;
        summary.passed += suite
            .tests
            .saturating_sub(suite.failures + suite.errors + suite.skipped);

        for case in &suite.cases {
            if case.status == "failed" || case.status == "error" {
                summary.failing_cases.push(case.clone());
            }
        }
        summary.suites.push(suite);
    }

    Ok(summary)
}

/// What works for Maven today, stated wherever always-on Maven capture is refused.
pub const MAVEN_SUPPORTED_TODAY: &str = "What works for Maven today: run a test under Rewind with `rewind check` from the Maven project root after `mvn test-compile` (Rewind reads the Maven test classpath from target/), and import a Surefire/Failsafe failure with `rewind import-failure --input target/surefire-reports/TEST-<Class>.xml`.";

/// Local Maven repository Maven itself would use for `project_dir`: `-Dmaven.repo.local=` from
/// `.mvn/maven.config`, `.mvn/jvm.config` or `MAVEN_OPTS`, then `<localRepository>` in
/// `~/.m2/settings.xml`, then `~/.m2/repository`. Read-only.
pub fn maven_local_repository(project_dir: &Path) -> Option<PathBuf> {
    const PROP: &str = "-Dmaven.repo.local=";
    let mut sources: Vec<String> = Vec::new();
    for name in ["maven.config", "jvm.config"] {
        if let Ok(raw) = fs::read_to_string(project_dir.join(".mvn").join(name)) {
            sources.push(raw);
        }
    }
    if let Ok(opts) = std::env::var("MAVEN_OPTS") {
        sources.push(opts);
    }
    for raw in &sources {
        if let Some(value) = raw
            .split_whitespace()
            .find_map(|tok| tok.strip_prefix(PROP))
            .map(|v| v.trim_matches('"'))
            .filter(|v| !v.is_empty())
        {
            let p = PathBuf::from(value);
            return Some(if p.is_relative() { project_dir.join(p) } else { p });
        }
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)?;
    let m2 = home.join(".m2");
    if let Ok(settings) = fs::read_to_string(m2.join("settings.xml")) {
        if let Some(repo) = extract_simple_tag_text(&settings, "localRepository") {
            if !repo.contains("${") {
                return Some(PathBuf::from(repo));
            }
        }
    }
    Some(m2.join("repository"))
}

/// Path of `<group>:<artifact>:<version>`'s jar inside a local Maven repository.
pub fn maven_artifact_jar_path(repo: &Path, group_id: &str, artifact_id: &str, version: &str) -> PathBuf {
    let mut p = repo.to_path_buf();
    for part in group_id.split('.') {
        p.push(part);
    }
    p.join(artifact_id)
        .join(version)
        .join(format!("{artifact_id}-{version}.jar"))
}

fn extension_artifact_for(cfg: &MavenInstallConfig) -> Option<PathBuf> {
    let repo = cfg
        .local_repository
        .clone()
        .or_else(|| maven_local_repository(&cfg.project_dir))?;
    Some(maven_artifact_jar_path(
        &repo,
        &cfg.extension_group_id,
        &cfg.extension_artifact_id,
        &cfg.extension_version,
    ))
}

/// Install or update the idempotent Rewind always-on configuration in `.mvn/extensions.xml` and `.mvn/jvm.config`.
///
/// Refuses, writing nothing, unless `project_dir` has a `pom.xml` and the extension jar resolves
/// from the local Maven repository: Maven refuses to start when a core extension cannot be resolved.
pub fn install_maven_always_on(cfg: &MavenInstallConfig) -> Result<MavenInstallResult> {
    if !cfg.project_dir.join("pom.xml").is_file() {
        bail!(
            "no pom.xml in '{}': install-maven only configures Maven projects; nothing was written",
            cfg.project_dir.display()
        );
    }
    let coords = format!(
        "{}:{}:{}",
        cfg.extension_group_id, cfg.extension_artifact_id, cfg.extension_version
    );
    let artifact = extension_artifact_for(cfg);
    if !artifact.as_deref().is_some_and(Path::is_file) {
        bail!(
            "the Rewind Maven extension ({coords}) is not shipped with this release of Rewind and was not found in the local Maven repository ({}). Always-on Maven failure capture is therefore unavailable; nothing was written to '{}' (Maven refuses to start when a core extension in .mvn/extensions.xml cannot be resolved). {MAVEN_SUPPORTED_TODAY}",
            artifact
                .as_deref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "no local repository found".to_string()),
            cfg.project_dir.join(".mvn").display()
        );
    }

    let previous = maven_install_status(&cfg.project_dir)?;
    let mvn_dir = cfg.project_dir.join(".mvn");

    let mut modified_files = Vec::new();

    // Read and validate both files before writing either, so a failure leaves no partial install.
    let extensions_path = mvn_dir.join("extensions.xml");
    let existing_ext = if extensions_path.is_file() {
        Some(
            fs::read_to_string(&extensions_path)
                .with_context(|| format!("failed to read {}", extensions_path.display()))?,
        )
    } else {
        None
    };
    let next_ext = upsert_extensions_xml(existing_ext.as_deref(), cfg)?;
    let jvm_config_path = mvn_dir.join("jvm.config");
    let existing_jvm = if jvm_config_path.is_file() {
        Some(
            fs::read_to_string(&jvm_config_path)
                .with_context(|| format!("failed to read {}", jvm_config_path.display()))?,
        )
    } else {
        None
    };
    let next_jvm = upsert_jvm_config(existing_jvm.as_deref(), cfg);

    fs::create_dir_all(&mvn_dir)
        .with_context(|| format!("failed to create {}", mvn_dir.display()))?;
    if existing_ext.as_deref() != Some(next_ext.as_str()) {
        fs::write(&extensions_path, &next_ext)
            .with_context(|| format!("failed to write {}", extensions_path.display()))?;
        modified_files.push(extensions_path);
    }

    if existing_jvm.as_deref() != Some(next_jvm.as_str()) {
        fs::write(&jvm_config_path, &next_jvm)
            .with_context(|| format!("failed to write {}", jvm_config_path.display()))?;
        modified_files.push(jvm_config_path);
    }

    let action = if modified_files.is_empty() {
        "noop"
    } else if previous.extensions_xml_configured || previous.jvm_config_configured {
        "updated"
    } else {
        "installed"
    };

    let status =
        maven_install_status_with_repo(&cfg.project_dir, cfg.local_repository.as_deref())?;
    Ok(MavenInstallResult {
        action: action.to_string(),
        status,
        modified_files,
    })
}

/// Remove only Rewind-managed configuration from `.mvn/extensions.xml` and `.mvn/jvm.config`.
pub fn uninstall_maven_always_on(project_dir: &Path) -> Result<MavenInstallResult> {
    let mvn_dir = project_dir.join(".mvn");
    let extensions_path = mvn_dir.join("extensions.xml");
    let jvm_config_path = mvn_dir.join("jvm.config");
    let mut modified_files = Vec::new();

    if extensions_path.is_file() {
        let existing = fs::read_to_string(&extensions_path)
            .with_context(|| format!("failed to read {}", extensions_path.display()))?;
        let stripped = strip_rewind_extension_block(&existing);
        if stripped != existing {
            if contains_extension_tag(&stripped) {
                fs::write(&extensions_path, &stripped)
                    .with_context(|| format!("failed to write {}", extensions_path.display()))?;
            } else {
                fs::remove_file(&extensions_path)
                    .with_context(|| format!("failed to remove {}", extensions_path.display()))?;
            }
            modified_files.push(extensions_path);
        }
    }

    if jvm_config_path.is_file() {
        let existing = fs::read_to_string(&jvm_config_path)
            .with_context(|| format!("failed to read {}", jvm_config_path.display()))?;
        let remaining_tokens: Vec<&str> = existing
            .split_whitespace()
            .filter(|tok| !is_rewind_jvm_token(tok))
            .collect();
        let had_rewind_tokens = existing.split_whitespace().any(is_rewind_jvm_token);
        if had_rewind_tokens {
            if remaining_tokens.is_empty() {
                fs::remove_file(&jvm_config_path)
                    .with_context(|| format!("failed to remove {}", jvm_config_path.display()))?;
            } else {
                let updated = format!("{}\n", remaining_tokens.join(" "));
                fs::write(&jvm_config_path, updated)
                    .with_context(|| format!("failed to write {}", jvm_config_path.display()))?;
            }
            modified_files.push(jvm_config_path);
        }
    }

    let action = if modified_files.is_empty() {
        "noop"
    } else {
        "uninstalled"
    };
    let status = maven_install_status(project_dir)?;

    Ok(MavenInstallResult {
        action: action.to_string(),
        status,
        modified_files,
    })
}

/// Inspect the current Rewind always-on Maven installation status for `project_dir`.
pub fn maven_install_status(project_dir: &Path) -> Result<MavenInstallStatus> {
    maven_install_status_with_repo(project_dir, None)
}

/// Like [`maven_install_status`], resolving the extension from `local_repository` when given.
pub fn maven_install_status_with_repo(
    project_dir: &Path,
    local_repository: Option<&Path>,
) -> Result<MavenInstallStatus> {
    let mvn_dir = project_dir.join(".mvn");
    let extensions_xml_path = mvn_dir.join("extensions.xml");
    let jvm_config_path = mvn_dir.join("jvm.config");

    let mut extensions_xml_configured = false;
    let mut extension_version = None;
    if extensions_xml_path.is_file() {
        let raw = fs::read_to_string(&extensions_xml_path)
            .with_context(|| format!("failed to read {}", extensions_xml_path.display()))?;
        if let Some((begin, end)) = find_rewind_block_bounds(&raw) {
            extensions_xml_configured = true;
            let block = &raw[begin..end];
            extension_version = extract_simple_tag_text(block, "version");
        } else if raw.contains(DEFAULT_MAVEN_EXTENSION_ARTIFACT_ID) {
            extensions_xml_configured = true;
        }
    }

    let mut jvm_config_configured = false;
    let mut profile_tier = None;
    if jvm_config_path.is_file() {
        let raw = fs::read_to_string(&jvm_config_path)
            .with_context(|| format!("failed to read {}", jvm_config_path.display()))?;
        for tok in raw.split_whitespace() {
            if tok == format!("{REWIND_JVM_ALWAYS_ON_PREFIX}true") {
                jvm_config_configured = true;
            } else if let Some(tier) = tok.strip_prefix(REWIND_JVM_PROFILE_PREFIX) {
                if !tier.is_empty() {
                    profile_tier = Some(tier.to_string());
                }
            }
        }
    }

    let version = extension_version
        .clone()
        .unwrap_or_else(|| DEFAULT_MAVEN_EXTENSION_VERSION.to_string());
    let extension_artifact_path = local_repository
        .map(Path::to_path_buf)
        .or_else(|| maven_local_repository(project_dir))
        .map(|repo| {
            maven_artifact_jar_path(
                &repo,
                DEFAULT_MAVEN_EXTENSION_GROUP_ID,
                DEFAULT_MAVEN_EXTENSION_ARTIFACT_ID,
                &version,
            )
        });
    let resolvable = extension_artifact_path.as_deref().is_some_and(Path::is_file);
    let mut warnings = Vec::new();
    if extensions_xml_configured && !resolvable {
        warnings.push(format!(
            "{} configures {DEFAULT_MAVEN_EXTENSION_GROUP_ID}:{DEFAULT_MAVEN_EXTENSION_ARTIFACT_ID}:{version}, which does not resolve from the local Maven repository ({}); the Rewind Maven extension is not shipped with this release and Maven will fail to start. Repair with `rewind install-maven --dir {} --uninstall`.",
            extensions_xml_path.display(),
            extension_artifact_path
                .as_deref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "no local repository found".to_string()),
            project_dir.display()
        ));
    }

    Ok(MavenInstallStatus {
        installed: extensions_xml_configured && jvm_config_configured,
        extensions_xml_configured,
        jvm_config_configured,
        profile_tier,
        extension_version,
        extensions_xml_path,
        jvm_config_path,
        resolvable,
        extension_artifact_path,
        warnings,
    })
}

#[derive(Default)]
struct PomMetadata {
    group_id: Option<String>,
    artifact_id: Option<String>,
    version: Option<String>,
    packaging: Option<String>,
    parent_group_id: Option<String>,
    parent_version: Option<String>,
    modules: Vec<String>,
}

fn parse_pom_metadata(xml: &str) -> PomMetadata {
    let mut meta = PomMetadata::default();
    let mut stack: Vec<String> = Vec::new();
    let mut text_buf = String::new();
    let mut seen_modules: BTreeSet<String> = BTreeSet::new();

    let mut cursor = XmlCursor::new(xml);
    while let Some(token) = cursor.next_token() {
        match token {
            XmlToken::Open {
                name,
                attrs: _,
                self_closing,
            } => {
                if !self_closing {
                    stack.push(local_tag_name(&name).to_string());
                    text_buf.clear();
                }
            }
            XmlToken::Text(t) => {
                if !stack.is_empty() {
                    text_buf.push_str(&decode_xml_entities(t));
                }
            }
            XmlToken::CData(c) => {
                if !stack.is_empty() {
                    text_buf.push_str(c);
                }
            }
            XmlToken::Close(name) => {
                let closing = local_tag_name(&name);
                let value = text_buf.trim().to_string();

                if !value.is_empty() {
                    match stack.as_slice() {
                        [p, g] if p == "project" && g == "groupId" => {
                            meta.group_id = Some(value);
                        }
                        [p, a] if p == "project" && a == "artifactId" => {
                            meta.artifact_id = Some(value);
                        }
                        [p, v] if p == "project" && v == "version" => {
                            meta.version = Some(value);
                        }
                        [p, pk] if p == "project" && pk == "packaging" => {
                            meta.packaging = Some(value);
                        }
                        [p, par, g] if p == "project" && par == "parent" && g == "groupId" => {
                            meta.parent_group_id = Some(value);
                        }
                        [p, par, v] if p == "project" && par == "parent" && v == "version" => {
                            meta.parent_version = Some(value);
                        }
                        [p, ms, m] if p == "project" && ms == "modules" && m == "module" => {
                            if seen_modules.insert(value.clone()) {
                                meta.modules.push(value);
                            }
                        }
                        _ => {}
                    }
                }

                text_buf.clear();
                while let Some(top) = stack.pop() {
                    if top == closing {
                        break;
                    }
                }
            }
        }
    }

    if meta.group_id.is_none() {
        meta.group_id = meta.parent_group_id.clone();
    }
    if meta.version.is_none() {
        meta.version = meta.parent_version.clone();
    }

    meta
}

fn join_relative_module_path(parent_rel: &str, child: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    if parent_rel != "." {
        for seg in parent_rel.split('/') {
            if !seg.is_empty() && seg != "." {
                parts.push(seg.to_string());
            }
        }
    }
    let normalized_child = child.replace('\\', "/");
    for comp in Path::new(&normalized_child).components() {
        match comp {
            Component::Normal(os) => parts.push(os.to_string_lossy().into_owned()),
            Component::ParentDir => {
                parts.pop();
            }
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
        }
    }
    if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

fn read_pom_sha256_or_fallback(pom_path: &Path, fallback_sha: &str) -> Result<String> {
    if pom_path.is_file() {
        let bytes = fs::read(pom_path)
            .with_context(|| format!("failed to read {}", pom_path.display()))?;
        Ok(sha256_hex(&bytes))
    } else {
        Ok(fallback_sha.to_string())
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn push_unique_entry(entries: &mut Vec<String>, seen: &mut HashSet<String>, entry: String) {
    if !entry.is_empty() && seen.insert(entry.clone()) {
        entries.push(entry);
    }
}

fn parse_testcase(
    cursor: &mut XmlCursor<'_>,
    attrs: &[(String, String)],
    self_closing: bool,
) -> MavenTestCaseResult {
    let class_name = find_attr(attrs, "classname").unwrap_or_default();
    let name = find_attr(attrs, "name").unwrap_or_default();
    let duration_secs = find_attr(attrs, "time")
        .and_then(|v| v.replace(',', "").parse::<f64>().ok())
        .unwrap_or(0.0);

    let mut status = "passed".to_string();
    let mut failure_type = None;
    let mut failure_message = None;
    let mut failure_detail = None;

    if !self_closing {
        while let Some(token) = cursor.next_token() {
            match token {
                XmlToken::Close(tag) if local_tag_name(&tag) == "testcase" => break,
                XmlToken::Open {
                    name: child_name,
                    attrs: child_attrs,
                    self_closing: child_self_closing,
                } => {
                    let local = local_tag_name(&child_name);
                    match local {
                        "failure" | "error" | "skipped" => {
                            status = match local {
                                "failure" => "failed".to_string(),
                                "error" => "error".to_string(),
                                _ => "skipped".to_string(),
                            };
                            failure_type = find_attr(&child_attrs, "type")
                                .filter(|s| !s.is_empty());
                            failure_message = find_attr(&child_attrs, "message");
                            if !child_self_closing {
                                let detail = collect_element_text(cursor, local);
                                let trimmed = detail.trim();
                                if !trimmed.is_empty() {
                                    failure_detail = Some(trimmed.to_string());
                                }
                            }
                        }
                        _ => {
                            if !child_self_closing {
                                skip_element(cursor, local);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    MavenTestCaseResult {
        class_name,
        name,
        duration_secs,
        status,
        failure_type,
        failure_message,
        failure_detail,
    }
}

fn collect_element_text(cursor: &mut XmlCursor<'_>, tag_name: &str) -> String {
    let mut out = String::new();
    let mut depth: usize = 1;
    while let Some(token) = cursor.next_token() {
        match token {
            XmlToken::Open {
                name,
                attrs: _,
                self_closing,
            } => {
                if !self_closing && local_tag_name(&name) == tag_name {
                    depth += 1;
                }
            }
            XmlToken::Close(name) => {
                if local_tag_name(&name) == tag_name {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
            }
            XmlToken::Text(t) => out.push_str(&decode_xml_entities(t)),
            XmlToken::CData(c) => out.push_str(c),
        }
    }
    out
}

fn skip_element(cursor: &mut XmlCursor<'_>, tag_name: &str) {
    let mut depth: usize = 1;
    while let Some(token) = cursor.next_token() {
        match token {
            XmlToken::Open {
                name,
                attrs: _,
                self_closing,
            } => {
                if !self_closing && local_tag_name(&name) == tag_name {
                    depth += 1;
                }
            }
            XmlToken::Close(name) => {
                if local_tag_name(&name) == tag_name {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
}

enum XmlToken<'a> {
    Open {
        name: String,
        attrs: Vec<(String, String)>,
        self_closing: bool,
    },
    Close(String),
    Text(&'a str),
    CData(&'a str),
}

struct XmlCursor<'a> {
    src: &'a str,
    pos: usize,
}

impl<'a> XmlCursor<'a> {
    fn new(src: &'a str) -> Self {
        Self { src, pos: 0 }
    }

    fn next_token(&mut self) -> Option<XmlToken<'a>> {
        loop {
            if self.pos >= self.src.len() {
                return None;
            }

            let rest = &self.src[self.pos..];
            if !rest.starts_with('<') {
                let end = rest.find('<').map(|i| self.pos + i).unwrap_or(self.src.len());
                let text = &self.src[self.pos..end];
                self.pos = end;
                return Some(XmlToken::Text(text));
            }

            if rest.starts_with("<!--") {
                if let Some(end) = rest[4..].find("-->") {
                    self.pos += 4 + end + 3;
                } else {
                    self.pos = self.src.len();
                }
                continue;
            }

            if rest.starts_with("<![CDATA[") {
                let content_start = self.pos + 9;
                if let Some(end) = self.src[content_start..].find("]]>") {
                    let cdata = &self.src[content_start..content_start + end];
                    self.pos = content_start + end + 3;
                    return Some(XmlToken::CData(cdata));
                } else {
                    let cdata = &self.src[content_start..];
                    self.pos = self.src.len();
                    return Some(XmlToken::CData(cdata));
                }
            }

            if rest.starts_with("<?") || rest.starts_with("<!") {
                if let Some(end) = rest[2..].find('>') {
                    self.pos += 2 + end + 1;
                } else {
                    self.pos = self.src.len();
                }
                continue;
            }

            if rest.starts_with("</") {
                if let Some(end) = rest[2..].find('>') {
                    let name = rest[2..2 + end].trim().to_string();
                    self.pos += 2 + end + 1;
                    return Some(XmlToken::Close(name));
                } else {
                    self.pos = self.src.len();
                    return None;
                }
            }

            let Some(rel_end) = find_tag_close_angle(&rest[1..]) else {
                self.pos = self.src.len();
                return None;
            };

            let tag_inner = &rest[1..1 + rel_end];
            self.pos += 1 + rel_end + 1;

            let trimmed = tag_inner.trim();
            let (body, self_closing) = if let Some(stripped) = trimmed.strip_suffix('/') {
                (stripped.trim(), true)
            } else {
                (trimmed, false)
            };

            let (name, attr_slice) = match body.find(char::is_whitespace) {
                Some(idx) => (&body[..idx], &body[idx..]),
                None => (body, ""),
            };
            if name.is_empty() {
                continue;
            }

            return Some(XmlToken::Open {
                name: name.to_string(),
                attrs: parse_xml_attrs(attr_slice),
                self_closing,
            });
        }
    }
}

fn find_tag_close_angle(s: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    for (idx, ch) in s.char_indices() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                }
            }
            None => match ch {
                '"' | '\'' => quote = Some(ch),
                '>' => return Some(idx),
                _ => {}
            },
        }
    }
    None
}

fn parse_xml_attrs(raw: &str) -> Vec<(String, String)> {
    let mut attrs = Vec::new();
    let mut pos = 0;

    while pos < raw.len() {
        let rest = &raw[pos..];
        let trimmed_offset = rest.len() - rest.trim_start().len();
        pos += trimmed_offset;
        if pos >= raw.len() {
            break;
        }

        let after_ws = &raw[pos..];
        let Some(eq_rel) = after_ws.find('=') else {
            break;
        };
        let key = after_ws[..eq_rel].trim();
        pos += eq_rel + 1;

        while pos < raw.len() && raw[pos..].chars().next().is_some_and(char::is_whitespace) {
            pos += raw[pos..].chars().next().map_or(1, char::len_utf8);
        }

        if pos >= raw.len() {
            break;
        }

        let quote = match raw[pos..].chars().next() {
            Some(q @ ('"' | '\'')) => {
                pos += 1;
                q
            }
            _ => break,
        };

        let val_rest = &raw[pos..];
        let Some(end_rel) = val_rest.find(quote) else {
            break;
        };
        let val = decode_xml_entities(&val_rest[..end_rel]);
        pos += end_rel + 1;

        if !key.is_empty() {
            attrs.push((key.to_string(), val));
        }
    }

    attrs
}

fn find_attr(attrs: &[(String, String)], key: &str) -> Option<String> {
    attrs
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.clone())
}

fn local_tag_name(name: &str) -> &str {
    name.rsplit(':').next().unwrap_or(name)
}

fn decode_xml_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }

    let mut out = String::with_capacity(input.len());
    let mut pos = 0;

    while pos < input.len() {
        let rest = &input[pos..];
        let Some(amp_rel) = rest.find('&') else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..amp_rel]);
        pos += amp_rel;

        let after_amp = &input[pos + 1..];
        if let Some(semi_rel) = after_amp.find(';') {
            let entity = &after_amp[..semi_rel];
            let decoded = match entity {
                "lt" => Some('<'),
                "gt" => Some('>'),
                "amp" => Some('&'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if entity.starts_with('#') => entity[1..]
                    .parse::<u32>()
                    .ok()
                    .and_then(char::from_u32),
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                pos += 1 + semi_rel + 1;
                continue;
            }
        }

        out.push('&');
        pos += 1;
    }

    out
}

fn render_extension_block(cfg: &MavenInstallConfig) -> String {
    format!(
        "  {REWIND_EXT_BEGIN}\n  <extension>\n    <groupId>{}</groupId>\n    <artifactId>{}</artifactId>\n    <version>{}</version>\n  </extension>\n  {REWIND_EXT_END}",
        cfg.extension_group_id, cfg.extension_artifact_id, cfg.extension_version
    )
}

fn upsert_extensions_xml(existing: Option<&str>, cfg: &MavenInstallConfig) -> Result<String> {
    let block = render_extension_block(cfg);
    let Some(raw) = existing.filter(|s| !s.trim().is_empty()) else {
        return Ok(format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<extensions>\n{block}\n</extensions>\n"
        ));
    };

    if let Some((begin, end)) = find_rewind_block_bounds(raw) {
        let prefix = raw[..begin].trim_end_matches([' ', '\t']);
        let suffix = &raw[end..];
        return Ok(format!("{prefix}{block}{suffix}"));
    }

    if let Some(close_idx) = raw.rfind("</extensions>") {
        let before = raw[..close_idx].trim_end_matches([' ', '\t', '\r', '\n']);
        let after = &raw[close_idx..];
        return Ok(format!("{before}\n{block}\n{after}"));
    }

    if let Some(self_close_idx) = raw.find("<extensions/>") {
        let before = &raw[..self_close_idx];
        let after = &raw[self_close_idx + "<extensions/>".len()..];
        return Ok(format!("{before}<extensions>\n{block}\n</extensions>{after}"));
    }

    bail!("existing .mvn/extensions.xml does not contain <extensions> root element")
}

fn find_rewind_block_bounds(raw: &str) -> Option<(usize, usize)> {
    let begin = raw.find(REWIND_EXT_BEGIN)?;
    let end_rel = raw[begin + REWIND_EXT_BEGIN.len()..].find(REWIND_EXT_END)?;
    let end = begin + REWIND_EXT_BEGIN.len() + end_rel + REWIND_EXT_END.len();
    Some((begin, end))
}

fn strip_rewind_extension_block(raw: &str) -> String {
    let Some((begin, end)) = find_rewind_block_bounds(raw) else {
        return raw.to_string();
    };
    let line_start = raw[..begin].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let prefix = if raw[line_start..begin].trim().is_empty() {
        &raw[..line_start]
    } else {
        &raw[..begin]
    };

    let after = &raw[end..];
    let suffix = after
        .strip_prefix("\r\n")
        .or_else(|| after.strip_prefix('\n'))
        .unwrap_or(after);

    format!("{prefix}{suffix}")
}

fn contains_extension_tag(raw: &str) -> bool {
    let mut cursor = XmlCursor::new(raw);
    while let Some(token) = cursor.next_token() {
        if let XmlToken::Open { name, .. } = token {
            if local_tag_name(&name) == "extension" {
                return true;
            }
        }
    }
    false
}

fn extract_simple_tag_text(raw: &str, tag: &str) -> Option<String> {
    let mut cursor = XmlCursor::new(raw);
    while let Some(token) = cursor.next_token() {
        if let XmlToken::Open {
            name,
            self_closing: false,
            ..
        } = token
        {
            if local_tag_name(&name) == tag {
                let text = collect_element_text(&mut cursor, tag);
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }
    None
}

fn is_rewind_jvm_token(token: &str) -> bool {
    token.starts_with(REWIND_JVM_ALWAYS_ON_PREFIX)
        || token.starts_with(REWIND_JVM_PROFILE_PREFIX)
        || token.starts_with(REWIND_JVM_AGENT_JAR_PREFIX)
}

fn upsert_jvm_config(existing: Option<&str>, cfg: &MavenInstallConfig) -> String {
    let mut tokens: Vec<String> = existing
        .unwrap_or("")
        .split_whitespace()
        .filter(|tok| !is_rewind_jvm_token(tok))
        .map(str::to_string)
        .collect();

    tokens.push(format!("{REWIND_JVM_ALWAYS_ON_PREFIX}{}", cfg.always_on));
    tokens.push(format!("{REWIND_JVM_PROFILE_PREFIX}{}", cfg.profile_tier));
    if let Some(ref jar) = cfg.agent_jar {
        tokens.push(format!("{REWIND_JVM_AGENT_JAR_PREFIX}{}", jar.display()));
    }

    format!("{}\n", tokens.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn discovers_multi_module_maven_hierarchy_and_skips_comments() {
        let dir = TempDir::new().unwrap();
        let root_pom = r#"<?xml version="1.0" encoding="UTF-8"?>
<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <!-- <groupId>com.wrong.commented</groupId> -->
  <groupId>com.example</groupId>
  <artifactId>demo-parent</artifactId>
  <version>2.1.0</version>
  <packaging>pom</packaging>
  <modules>
    <module>module-a</module>
    <!-- <module>disabled-module</module> -->
    <module>module-b</module>
  </modules>
  <dependencies>
    <dependency>
      <groupId>org.junit.jupiter</groupId>
      <artifactId>junit-jupiter</artifactId>
      <version>5.10.0</version>
    </dependency>
  </dependencies>
</project>
"#;
        fs::write(dir.path().join("pom.xml"), root_pom).unwrap();

        fs::create_dir_all(dir.path().join("module-a")).unwrap();
        fs::write(
            dir.path().join("module-a").join("pom.xml"),
            r#"<project>
  <parent>
    <groupId>com.example</groupId>
    <artifactId>demo-parent</artifactId>
    <version>2.1.0</version>
  </parent>
  <artifactId>module-a</artifactId>
</project>
"#,
        )
        .unwrap();

        fs::create_dir_all(dir.path().join("module-b")).unwrap();
        fs::write(
            dir.path().join("module-b").join("pom.xml"),
            r#"<project>
  <parent>
    <groupId>com.example</groupId>
    <artifactId>demo-parent</artifactId>
    <version>2.1.0</version>
  </parent>
  <artifactId>module-b</artifactId>
  <packaging>war</packaging>
</project>
"#,
        )
        .unwrap();

        let modules = discover_maven_modules(dir.path()).unwrap();
        assert_eq!(modules.len(), 3);

        assert_eq!(modules[0].relative_path, ".");
        assert_eq!(modules[0].group_id.as_deref(), Some("com.example"));
        assert_eq!(modules[0].artifact_id.as_deref(), Some("demo-parent"));
        assert_eq!(modules[0].version.as_deref(), Some("2.1.0"));
        assert_eq!(modules[0].packaging, "pom");
        assert_eq!(modules[0].modules, vec!["module-a", "module-b"]);

        assert_eq!(modules[1].relative_path, "module-a");
        assert_eq!(modules[1].group_id.as_deref(), Some("com.example"));
        assert_eq!(modules[1].artifact_id.as_deref(), Some("module-a"));
        assert_eq!(modules[1].version.as_deref(), Some("2.1.0"));
        assert_eq!(modules[1].packaging, "jar");

        assert_eq!(modules[2].relative_path, "module-b");
        assert_eq!(modules[2].packaging, "war");
    }

    #[test]
    fn classpath_cache_miss_hit_and_pom_edit_invalidation() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("pom.xml"),
            "<project><groupId>com.acme</groupId><artifactId>app</artifactId><version>1.0</version></project>\n",
        )
        .unwrap();
        let modules = discover_maven_modules(dir.path()).unwrap();
        let module = &modules[0];

        let sep = if cfg!(windows) { ";" } else { ":" };
        let mut runner_calls = 0usize;

        let first = resolve_maven_classpath_with(dir.path(), module, "test", |inv| {
            runner_calls += 1;
            fs::write(
                &inv.output_file,
                format!("/repo/junit.jar{sep}/repo/assertj.jar\n"),
            )
            .unwrap();
            Ok(MavenCommandOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        })
        .unwrap();

        assert!(!first.cache_hit);
        assert_eq!(runner_calls, 1);
        assert!(first.cache_file.is_file());
        assert_eq!(
            first.entries,
            vec![
                module.test_classes_dir.display().to_string(),
                module.main_classes_dir.display().to_string(),
                "/repo/junit.jar".to_string(),
                "/repo/assertj.jar".to_string(),
            ]
        );

        let second = resolve_maven_classpath_with(dir.path(), module, "test", |_| {
            runner_calls += 1;
            panic!("runner must not be called on cache hit");
        })
        .unwrap();
        assert!(second.cache_hit);
        assert_eq!(runner_calls, 1);
        assert_eq!(second.classpath, first.classpath);

        // Editing pom.xml invalidates the cache key immediately.
        fs::write(
            dir.path().join("pom.xml"),
            "<project><groupId>com.acme</groupId><artifactId>app</artifactId><version>1.1</version></project>\n",
        )
        .unwrap();

        let third = resolve_maven_classpath_with(dir.path(), module, "test", |inv| {
            runner_calls += 1;
            fs::write(&inv.output_file, "/repo/junit-new.jar\n").unwrap();
            Ok(MavenCommandOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert!(!third.cache_hit);
        assert_eq!(runner_calls, 2);
        assert_ne!(third.cache_key, first.cache_key);
        assert!(third.entries.contains(&"/repo/junit-new.jar".to_string()));
    }

    #[test]
    fn parses_surefire_and_failsafe_xml_with_entities_and_cdata() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuite name="com.example.RaceTest" time="1.25" tests="4" errors="1" skipped="1" failures="1">
  <properties>
    <property name="java.version" value="21"/>
  </properties>
  <testcase classname="com.example.RaceTest" name="passesCleanly" time="0.10"/>
  <testcase classname="com.example.RaceTest" name="failsAssertion" time="0.45">
    <failure type="org.opentest4j.AssertionFailedError" message="expected: &lt;true&gt; but was: &lt;false&gt; &amp; &quot;bad&quot;">
      <![CDATA[org.opentest4j.AssertionFailedError: expected: <true>
	at com.example.RaceTest.failsAssertion(RaceTest.java:42)]]>
    </failure>
  </testcase>
  <testcase classname="com.example.RaceTest" name="throwsException" time="0.50">
    <error type="java.lang.IllegalStateException" message="boom">java.lang.IllegalStateException: boom &lt;root&gt;</error>
  </testcase>
  <testcase classname="com.example.RaceTest" name="skippedCase" time="0.00">
    <skipped message="Flaky on CI"/>
  </testcase>
</testsuite>
"#;

        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("pom.xml"),
            "<project><groupId>com.example</groupId><artifactId>demo</artifactId><version>1.0</version></project>",
        )
        .unwrap();
        let modules = discover_maven_modules(dir.path()).unwrap();
        let module = &modules[0];

        fs::create_dir_all(&module.surefire_reports_dir).unwrap();
        fs::write(
            module.surefire_reports_dir.join("TEST-com.example.RaceTest.xml"),
            xml,
        )
        .unwrap();

        fs::create_dir_all(&module.failsafe_reports_dir).unwrap();
        fs::write(
            module.failsafe_reports_dir.join("TEST-com.example.RaceIT.xml"),
            r#"<testsuite name="com.example.RaceIT" time="0.2" tests="1" errors="0" skipped="0" failures="0">
  <testcase classname="com.example.RaceIT" name="verifyEndpoint" time="0.2"/>
</testsuite>"#,
        )
        .unwrap();

        let summary = collect_maven_test_reports(module).unwrap();
        assert_eq!(summary.suites.len(), 2);
        assert_eq!(summary.total_tests, 5);
        assert_eq!(summary.passed, 2);
        assert_eq!(summary.failed, 1);
        assert_eq!(summary.errors, 1);
        assert_eq!(summary.skipped, 1);
        assert_eq!(summary.failing_cases.len(), 2);

        let fail_case = &summary.suites[1].cases[1];
        assert_eq!(fail_case.status, "failed");
        assert_eq!(
            fail_case.failure_type.as_deref(),
            Some("org.opentest4j.AssertionFailedError")
        );
        assert_eq!(
            fail_case.failure_message.as_deref(),
            Some("expected: <true> but was: <false> & \"bad\"")
        );
        assert!(fail_case
            .failure_detail
            .as_deref()
            .unwrap()
            .contains("RaceTest.java:42"));

        let err_case = &summary.suites[1].cases[2];
        assert_eq!(err_case.status, "error");
        assert_eq!(
            err_case.failure_detail.as_deref(),
            Some("java.lang.IllegalStateException: boom <root>")
        );

        let skip_case = &summary.suites[1].cases[3];
        assert_eq!(skip_case.status, "skipped");
        assert_eq!(skip_case.failure_message.as_deref(), Some("Flaky on CI"));
    }

    #[test]
    fn install_status_idempotency_and_uninstall_preserve_existing_config() {
        let dir = TempDir::new().unwrap();
        let mvn_dir = dir.path().join(".mvn");
        fs::create_dir_all(&mvn_dir).unwrap();

        let existing_ext = r#"<?xml version="1.0" encoding="UTF-8"?>
<extensions>
  <extension>
    <groupId>com.gradle</groupId>
    <artifactId>develocity-maven-extension</artifactId>
    <version>1.21</version>
  </extension>
</extensions>
"#;
        fs::write(mvn_dir.join("extensions.xml"), existing_ext).unwrap();
        fs::write(mvn_dir.join("jvm.config"), "-Xmx2g -XX:+UseG1GC\n").unwrap();
        write_minimal_pom(dir.path());
        let repo = TempDir::new().unwrap();
        publish_fake_extension(repo.path(), DEFAULT_MAVEN_EXTENSION_VERSION);

        let cfg = MavenInstallConfig {
            project_dir: dir.path().to_path_buf(),
            agent_jar: Some(PathBuf::from("/opt/rewind/rewind-agent.jar")),
            local_repository: Some(repo.path().to_path_buf()),
            ..Default::default()
        };

        let first = install_maven_always_on(&cfg).unwrap();
        assert_eq!(first.action, "installed");
        assert!(first.status.installed);
        assert!(first.status.extensions_xml_configured);
        assert!(first.status.jvm_config_configured);
        assert_eq!(first.status.profile_tier.as_deref(), Some("tier0"));
        assert_eq!(first.status.extension_version.as_deref(), Some("0.1.0"));

        let ext_after = fs::read_to_string(mvn_dir.join("extensions.xml")).unwrap();
        assert!(ext_after.contains("develocity-maven-extension"));
        assert!(ext_after.contains("rewind-maven-extension"));

        let jvm_after = fs::read_to_string(mvn_dir.join("jvm.config")).unwrap();
        assert!(jvm_after.contains("-Xmx2g"));
        assert!(jvm_after.contains("-XX:+UseG1GC"));
        assert!(jvm_after.contains("-Drewind.maven.alwaysOn=true"));
        assert!(jvm_after.contains("-Drewind.profile=tier0"));
        assert!(jvm_after.contains("-Drewind.agentJar=/opt/rewind/rewind-agent.jar"));

        // Re-running install must be idempotent with no duplicate entries.
        let second = install_maven_always_on(&cfg).unwrap();
        assert_eq!(second.action, "noop");
        assert!(second.modified_files.is_empty());
        let ext_second = fs::read_to_string(mvn_dir.join("extensions.xml")).unwrap();
        assert_eq!(ext_second.matches("rewind-maven-extension").count(), 1);

        // Uninstall preserves third-party extension and user JVM options.
        let uninstalled = uninstall_maven_always_on(dir.path()).unwrap();
        assert_eq!(uninstalled.action, "uninstalled");
        assert!(!uninstalled.status.installed);
        assert!(!uninstalled.status.extensions_xml_configured);
        assert!(!uninstalled.status.jvm_config_configured);

        let ext_final = fs::read_to_string(mvn_dir.join("extensions.xml")).unwrap();
        assert!(ext_final.contains("develocity-maven-extension"));
        assert!(!ext_final.contains("rewind-maven-extension"));

        let jvm_final = fs::read_to_string(mvn_dir.join("jvm.config")).unwrap();
        assert_eq!(jvm_final.trim(), "-Xmx2g -XX:+UseG1GC");
    }

    #[test]
    fn uninstall_removes_files_when_only_rewind_entries_existed() {
        let dir = TempDir::new().unwrap();
        write_minimal_pom(dir.path());
        let repo = TempDir::new().unwrap();
        publish_fake_extension(repo.path(), DEFAULT_MAVEN_EXTENSION_VERSION);
        let cfg = MavenInstallConfig {
            project_dir: dir.path().to_path_buf(),
            local_repository: Some(repo.path().to_path_buf()),
            ..Default::default()
        };

        let installed = install_maven_always_on(&cfg).unwrap();
        assert_eq!(installed.action, "installed");
        assert!(installed.status.resolvable);
        assert!(installed.status.warnings.is_empty());
        assert!(installed.status.extensions_xml_path.is_file());
        assert!(installed.status.jvm_config_path.is_file());

        let uninstalled = uninstall_maven_always_on(dir.path()).unwrap();
        assert_eq!(uninstalled.action, "uninstalled");
        assert!(!uninstalled.status.installed);
        assert!(!uninstalled.status.extensions_xml_path.exists());
        assert!(!uninstalled.status.jvm_config_path.exists());

        let noop = uninstall_maven_always_on(dir.path()).unwrap();
        assert_eq!(noop.action, "noop");
        assert!(noop.modified_files.is_empty());
    }

    fn write_minimal_pom(dir: &Path) {
        fs::write(
            dir.join("pom.xml"),
            "<project><modelVersion>4.0.0</modelVersion><groupId>com.acme</groupId><artifactId>demo</artifactId><version>1.0</version></project>\n",
        )
        .unwrap();
    }

    fn publish_fake_extension(repo: &Path, version: &str) {
        let jar = maven_artifact_jar_path(
            repo,
            DEFAULT_MAVEN_EXTENSION_GROUP_ID,
            DEFAULT_MAVEN_EXTENSION_ARTIFACT_ID,
            version,
        );
        fs::create_dir_all(jar.parent().unwrap()).unwrap();
        fs::write(jar, b"PK\x05\x06").unwrap();
    }

    #[test]
    fn install_refuses_and_writes_nothing_when_extension_unresolvable() {
        let dir = TempDir::new().unwrap();
        write_minimal_pom(dir.path());
        let empty_repo = TempDir::new().unwrap();
        let cfg = MavenInstallConfig {
            project_dir: dir.path().to_path_buf(),
            local_repository: Some(empty_repo.path().to_path_buf()),
            ..Default::default()
        };
        let err = install_maven_always_on(&cfg).unwrap_err().to_string();
        assert!(err.contains("not shipped with this release"), "{err}");
        assert!(err.contains("rewind import-failure"), "{err}");
        assert!(!dir.path().join(".mvn").exists(), "nothing may be written");
    }

    #[test]
    fn install_refuses_without_pom_before_any_write() {
        let dir = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();
        publish_fake_extension(repo.path(), DEFAULT_MAVEN_EXTENSION_VERSION);
        let cfg = MavenInstallConfig {
            project_dir: dir.path().to_path_buf(),
            local_repository: Some(repo.path().to_path_buf()),
            ..Default::default()
        };
        let err = install_maven_always_on(&cfg).unwrap_err().to_string();
        assert!(err.contains("no pom.xml"), "{err}");
        assert!(!dir.path().join(".mvn").exists());
    }

    #[test]
    fn status_distinguishes_configured_from_resolvable() {
        let dir = TempDir::new().unwrap();
        write_minimal_pom(dir.path());
        let repo = TempDir::new().unwrap();
        publish_fake_extension(repo.path(), DEFAULT_MAVEN_EXTENSION_VERSION);
        let cfg = MavenInstallConfig {
            project_dir: dir.path().to_path_buf(),
            local_repository: Some(repo.path().to_path_buf()),
            ..Default::default()
        };
        install_maven_always_on(&cfg).unwrap();

        let ok = maven_install_status_with_repo(dir.path(), Some(repo.path())).unwrap();
        assert!(ok.installed && ok.resolvable && ok.warnings.is_empty());

        // Same configuration, but the artifact is not in this repository: configured, unresolvable.
        let empty_repo = TempDir::new().unwrap();
        let broken = maven_install_status_with_repo(dir.path(), Some(empty_repo.path())).unwrap();
        assert!(broken.installed);
        assert!(!broken.resolvable);
        assert_eq!(broken.warnings.len(), 1);
        assert!(broken.warnings[0].contains("--uninstall"));

        // `.mvn/maven.config` -Dmaven.repo.local is honoured by the auto-detected repository.
        fs::write(
            dir.path().join(".mvn/maven.config"),
            format!("-Dmaven.repo.local={}\n", repo.path().display()),
        )
        .unwrap();
        assert_eq!(
            maven_local_repository(dir.path()).as_deref(),
            Some(repo.path())
        );
        assert!(maven_install_status(dir.path()).unwrap().resolvable);
    }

    #[test]
    fn submodule_classpath_resolution_uses_reactor_root_pl_am_while_root_stays_direct() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("pom.xml"),
            "<project>\
             <modelVersion>4.0.0</modelVersion>\
             <groupId>com.acme</groupId><artifactId>reactor</artifactId><version>1.0</version>\
             <packaging>pom</packaging>\
             <modules><module>common-lib</module><module>service-a</module></modules>\
             </project>\n",
        )
        .unwrap();
        for sub in ["common-lib", "service-a"] {
            let sub_dir = dir.path().join(sub);
            fs::create_dir_all(&sub_dir).unwrap();
            fs::write(
                sub_dir.join("pom.xml"),
                format!(
                    "<project><modelVersion>4.0.0</modelVersion><artifactId>{sub}</artifactId></project>\n"
                ),
            )
            .unwrap();
        }

        let modules = discover_maven_modules(dir.path()).unwrap();
        let root_mod = modules.iter().find(|m| m.relative_path == ".").unwrap();
        let sub_mod = modules
            .iter()
            .find(|m| m.relative_path == "service-a")
            .unwrap();

        let root_pom_str = dir.path().join("pom.xml").display().to_string();

        // 1. Submodule uses reactor root `-f <root>/pom.xml -pl service-a -am`.
        let mut sub_inv_args = Vec::new();
        let mut sub_work_dir = PathBuf::new();
        let sub_res = resolve_maven_classpath_with(dir.path(), sub_mod, "test", |inv| {
            sub_inv_args = inv.args.clone();
            sub_work_dir = inv.work_dir.clone();
            fs::write(&inv.output_file, "/repo/sibling.jar\n").unwrap();
            Ok(MavenCommandOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(sub_work_dir, dir.path());
        assert_eq!(sub_inv_args[0..6], [
            "-f",
            root_pom_str.as_str(),
            "-pl",
            "service-a",
            "-am",
            "dependency:build-classpath",
        ]);
        assert!(sub_inv_args.contains(&"-DincludeScope=test".to_string()));
        assert!(sub_inv_args.iter().any(|a| a.starts_with("-Dmdep.outputFile=")));
        assert_eq!(sub_inv_args.last().map(String::as_str), Some("-q"));
        assert!(sub_res.entries.contains(&"/repo/sibling.jar".to_string()));

        // 2. Root module continues to use `-f <root>/pom.xml dependency:build-classpath` without `-pl`/`-am`.
        let mut root_inv_args = Vec::new();
        let _root_res = resolve_maven_classpath_with(dir.path(), root_mod, "test", |inv| {
            root_inv_args = inv.args.clone();
            fs::write(&inv.output_file, "/repo/root.jar\n").unwrap();
            Ok(MavenCommandOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(
            root_inv_args[0..3],
            ["-f", root_pom_str.as_str(), "dependency:build-classpath"]
        );
        assert!(!root_inv_args.contains(&"-pl".to_string()));
        assert!(!root_inv_args.contains(&"-am".to_string()));
    }
}
