pub mod agent;
pub mod worker;

use agent::{find_agent_jar, find_java_executable, resolve_cached_java_executable};
use anyhow::{bail, Result};
use clap::{Args, ValueEnum};
use rewind_cli_common::cli::CheckArgs;
use rewind_cli_common::commands::{CliBackend, ExistingRunContext, ResolvedRunContext};
use rewind_core::classpath_audit::{detect_classpath_duplicates, ClasspathDuplicate};
use rewind_core::hash::{
    hash_jvm_inputs_with_config_in, is_uncacheable_inputs_hash, UNCACHEABLE_INPUTS_HASH_PREFIX,
};
use rewind_core::jdk_toolchain::{validate_jdk_version, JdkVendor};
use rewind_core::runner::WorkerAdapter;
use rewind_core::schema::{
    RunRecord, RuntimeKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
};
use std::path::{Path, PathBuf};
use worker::JvmWorker;

/// Hermetic GPLv2+CE JDK vendor choices accepted on `--jdk-vendor` / `--vendor`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum CliJdkVendor {
    Temurin,
    Zulu,
    ZuluCrac,
    Microsoft,
    Corretto,
    Openjdk,
}

impl From<CliJdkVendor> for JdkVendor {
    fn from(value: CliJdkVendor) -> Self {
        match value {
            CliJdkVendor::Temurin => JdkVendor::Temurin,
            CliJdkVendor::Zulu => JdkVendor::Zulu,
            CliJdkVendor::ZuluCrac => JdkVendor::ZuluCrac,
            CliJdkVendor::Microsoft => JdkVendor::Microsoft,
            CliJdkVendor::Corretto => JdkVendor::Corretto,
            CliJdkVendor::Openjdk => JdkVendor::Openjdk,
        }
    }
}

fn fold_clock_epoch_ms_into_inputs_hash(inputs_hash: String, clock_epoch_ms: Option<i64>) -> String {
    let Some(epoch_ms) = clock_epoch_ms else {
        return inputs_hash;
    };
    let uncacheable = is_uncacheable_inputs_hash(&inputs_hash);
    let mut material = Vec::with_capacity(inputs_hash.len() + 24);
    material.extend_from_slice(inputs_hash.as_bytes());
    material.extend_from_slice(b"\0clock_epoch_ms:");
    material.extend_from_slice(&epoch_ms.to_le_bytes());
    let digest = format!("sha256:{}", rewind_core::hash::sha256_hex(&material));
    if uncacheable {
        format!("{UNCACHEABLE_INPUTS_HASH_PREFIX}{digest}")
    } else {
        digest
    }
}

#[derive(Clone, Debug, Default, Args)]
pub struct JvmCliExtra {
    #[arg(long, global = true, value_name = "CLASSPATH")]
    pub cp: Option<String>,

    #[arg(long, global = true, value_name = "PATH")]
    pub agent_jar: Option<PathBuf>,

    #[arg(long, global = true)]
    pub junit: bool,

    /// Extra JVM option for the worker JVM (repeatable; values may start with `-`, e.g. `--jvm-arg -Dk=v`).
    #[arg(long = "jvm-arg", global = true, value_name = "ARG", allow_hyphen_values = true)]
    pub jvm_args: Vec<String>,

    /// Hermetic GPLv2+CE JDK vendor cached via `rewind setup jdk`.
    #[arg(long, global = true, value_enum, value_name = "VENDOR")]
    pub jdk_vendor: Option<CliJdkVendor>,

    /// Hermetic JDK major version (`8`, `11`, `17`, `19`, `21`, `25`) cached via `rewind setup jdk`.
    #[arg(long, global = true, value_name = "VER")]
    pub jdk_version: Option<u16>,

    /// Gradle test task name or path (e.g. `integrationTest` or `:app:integrationTest`).
    #[arg(long = "gradle-task", global = true, value_name = "TASK")]
    pub gradle_task: Option<String>,

    /// Extra Gradle CLI argument forwarded to the Gradle classpath probe (repeatable; values may start with `-`, e.g. `--gradle-arg -Pfoo=bar`).
    #[arg(long = "gradle-arg", global = true, value_name = "ARG", allow_hyphen_values = true)]
    pub gradle_args: Vec<String>,

    /// Package prefix to include in Rewind bytecode instrumentation (repeatable; forwarded as `-Drewind.include=...`).
    #[arg(long = "include-package", global = true, value_name = "PKG")]
    pub include_packages: Vec<String>,

    /// Package prefix to exclude from Rewind bytecode instrumentation (repeatable; forwarded as `-Drewind.exclude=...`).
    #[arg(long = "exclude-package", global = true, value_name = "PKG")]
    pub exclude_packages: Vec<String>,

    /// Precomputed class summary file path forwarded as `-Drewind.classSummaryFile=<PATH>`.
    #[arg(long = "class-summary-file", global = true, value_name = "PATH")]
    pub class_summary_file: Option<PathBuf>,

    /// Enable static undo log optimization (`-Drewind.staticUndoLog=true`).
    #[arg(long = "static-undo-log", global = true)]
    pub static_undo_log: bool,

    /// Instrumented JAR cache directory forwarded as `-Drewind.jarCacheDir=<PATH>`.
    #[arg(long = "jar-cache-dir", global = true, value_name = "PATH")]
    pub jar_cache_dir: Option<PathBuf>,

    /// Optional Leyden AOT (`-XX:AOTCache=`) or CDS (`-XX:SharedArchiveFile=`) cache path.
    #[arg(long = "aot-cache", global = true, value_name = "PATH")]
    pub aot_cache: Option<PathBuf>,
}

/// Resolve and validate `--target-bci-set` once (file path, inline JSON object/array, or
/// compact list) and return the canonical single-line JSON array the agent parses. Invalid
/// specs fail here, before any JVM starts; the canonical value (not a path) is what lands in
/// `-Drewind.targetBciSet=` and so in the recorded command that replay/fork reuse.
fn canonical_target_bci_set(spec: Option<&str>) -> Result<Option<String>> {
    spec.map(|s| {
        rewind_core::classfile::slicer::TargetBciSet::from_path_or_json(s)
            .map(|set| set.to_canonical_wire())
    })
    .transpose()
}

fn split_package_items<'a>(raw: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut items = Vec::new();
    for entry in raw {
        for part in entry.split([',', ';']) {
            let trimmed = part.trim();
            if !trimmed.is_empty() && !items.iter().any(|existing| existing == trimmed) {
                items.push(trimmed.to_string());
            }
        }
    }
    items
}

fn merge_package_scope_arg(jvm_args: &mut Vec<String>, prop_prefix: &str, packages: &[String]) {
    let items = split_package_items(packages.iter().map(String::as_str));
    if items.is_empty() {
        return;
    }
    if let Some(existing_arg) = jvm_args.iter_mut().find(|a| a.starts_with(prop_prefix)) {
        let mut merged = split_package_items([&existing_arg[prop_prefix.len()..]]);
        for item in items {
            if !merged.iter().any(|existing| existing == &item) {
                merged.push(item);
            }
        }
        *existing_arg = format!("{prop_prefix}{}", merged.join(","));
    } else {
        jvm_args.push(format!("{prop_prefix}{}", items.join(",")));
    }
}

fn append_wave2b_jvm_args(
    jvm_args: &mut Vec<String>,
    extra: &JvmCliExtra,
    target_bci_set: Option<&str>,
    jdk_major: Option<u16>,
) {
    if let Some(ref p) = extra.class_summary_file {
        if !jvm_args
            .iter()
            .any(|a| a.starts_with("-Drewind.classSummaryFile="))
        {
            jvm_args.push(format!("-Drewind.classSummaryFile={}", p.display()));
        }
    }
    if let Some(s) = target_bci_set {
        let trimmed = s.trim();
        if !trimmed.is_empty()
            && !jvm_args
                .iter()
                .any(|a| a.starts_with("-Drewind.targetBciSet="))
        {
            jvm_args.push(format!("-Drewind.targetBciSet={trimmed}"));
        }
    }
    if extra.static_undo_log
        && !jvm_args
            .iter()
            .any(|a| a.starts_with("-Drewind.staticUndoLog="))
    {
        jvm_args.push("-Drewind.staticUndoLog=true".to_string());
    }
    if let Some(ref p) = extra.jar_cache_dir {
        if !jvm_args
            .iter()
            .any(|a| a.starts_with("-Drewind.jarCacheDir="))
        {
            jvm_args.push(format!("-Drewind.jarCacheDir={}", p.display()));
        }
    }
    if let Some(ref p) = extra.aot_cache {
        if !jvm_args
            .iter()
            .any(|a| a.starts_with("-XX:AOTCache=") || a.starts_with("-XX:SharedArchiveFile="))
        {
            if let Some(flag) = worker::resolve_aot_cache_flag(p, jdk_major) {
                jvm_args.push(flag);
            }
        }
    }
    merge_package_scope_arg(jvm_args, "-Drewind.include=", &extra.include_packages);
    merge_package_scope_arg(jvm_args, "-Drewind.exclude=", &extra.exclude_packages);
}

fn append_env_class_summary_file_arg(jvm_args: &mut Vec<String>, env_override: Option<&str>) {
    if jvm_args
        .iter()
        .any(|a| a.starts_with("-Drewind.classSummaryFile="))
    {
        return;
    }
    let val = match env_override {
        Some(v) => Some(v.to_string()),
        None => std::env::var("REWIND_CLASS_SUMMARY_FILE").ok(),
    };
    if let Some(raw) = val {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            jvm_args.push(format!("-Drewind.classSummaryFile={trimmed}"));
        }
    }
}

pub struct JvmBackend {
    pub extra: JvmCliExtra,
}

/// Detect duplicate `.class` files and non-`META-INF/` resources across JVM classpath entries.
pub fn detect_jvm_classpath_duplicates(cp_entries: &[PathBuf]) -> Result<Vec<ClasspathDuplicate>> {
    detect_classpath_duplicates(cp_entries)
}

fn format_duplicate_classpath_warning(dups: &[ClasspathDuplicate]) -> Option<String> {
    let differing: Vec<&ClasspathDuplicate> = dups.iter().filter(|d| d.bytes_differ).collect();
    if differing.is_empty() {
        return None;
    }

    let mut lines = vec![format!(
        "warning: detected {} duplicate classpath resource(s) with differing bytes (--shuffle-classpath may expose linkage differences):",
        differing.len()
    )];
    for dup in differing.iter().take(10) {
        let shadowed: Vec<&str> = dup
            .shadowed
            .iter()
            .map(|c| c.classpath_entry.as_str())
            .collect();
        lines.push(format!(
            "  - {} (winner: {}, shadowed: [{}])",
            dup.resource_path,
            dup.winner.classpath_entry,
            shadowed.join(", ")
        ));
    }
    if differing.len() > 10 {
        lines.push(format!("  ... and {} more", differing.len() - 10));
    }
    Some(lines.join("\n"))
}

fn warn_on_differing_classpath_duplicates(cp_entries: &[PathBuf]) {
    if let Ok(dups) = detect_jvm_classpath_duplicates(cp_entries) {
        if let Some(msg) = format_duplicate_classpath_warning(&dups) {
            eprintln!("{msg}");
        }
    }
}

fn is_worker_synthesized_jvm_arg_for_inputs_hash(arg: &str) -> bool {
    arg.starts_with("-Drewind.classpathOrigin=")
        || arg.starts_with("-Drewind.granularity=")
        || arg == "-Drewind.autoByteBuddyAgent=true"
        || arg == "-XX:TieredStopAtLevel=1"
        || arg == "-XX:+TieredCompilation"
        || arg == "-XX:+UseSerialGC"
        || arg == "-XX:-UsePerfData"
        || arg == "-Duser.timezone=UTC"
        || arg == "-Duser.timezone="
        || arg == "-Dfile.encoding=UTF-8"
        || arg.starts_with("-Duser.country=")
        || arg.starts_with("-Duser.language=")
        || arg.starts_with("-Duser.variant=")
        || arg == "-Duser.variant"
        || arg == "-ea"
}

fn jvm_args_for_inputs_hash(jvm_args: &[String]) -> Vec<String> {
    jvm_args
        .iter()
        .filter(|arg| !is_worker_synthesized_jvm_arg_for_inputs_hash(arg))
        .cloned()
        .collect()
}

fn last_jvm_sysprop<'a>(jvm_args: &'a [String], key: &str) -> Option<&'a str> {
    let prefix = format!("-D{key}=");
    jvm_args
        .iter()
        .rev()
        .find_map(|arg| arg.strip_prefix(&prefix))
        .map(str::trim)
        .filter(|val| !val.is_empty())
}

fn non_default_locale_pair(lang: Option<&str>, country: Option<&str>) -> Option<String> {
    let l = lang.unwrap_or("").trim();
    let c = country.unwrap_or("").trim();
    if l.is_empty() && c.is_empty() {
        return None;
    }
    if c.is_empty() {
        Some(l.to_string())
    } else {
        Some(format!("{l}_{c}"))
    }
}

fn normalized_jvm_timezone_for_hash<'a>(
    raw_tz: &'a str,
    perturbations: &rewind_core::schema::PerturbationConfig,
    seed: u64,
) -> &'a str {
    let trimmed = raw_tz.trim();
    if trimmed.is_empty() {
        return DEFAULT_TIMEZONE;
    }
    if perturbations.tz_chaos
        && trimmed == rewind_core::prng::perturbation_caps::chaos_timezone_for_seed(seed)
    {
        return DEFAULT_TIMEZONE;
    }
    if perturbations.clock_epoch == Some(rewind_core::schema::ClockEpoch::Dst)
        && trimmed == rewind_core::prng::perturbation_caps::DST_TIMEZONE
    {
        return DEFAULT_TIMEZONE;
    }
    trimmed
}

fn normalized_jvm_locale_for_hash<'a>(
    raw_locale: &'a str,
    perturbations: &rewind_core::schema::PerturbationConfig,
    seed: u64,
) -> &'a str {
    let trimmed = raw_locale.trim();
    if trimmed.is_empty() {
        return DEFAULT_LOCALE;
    }
    if perturbations.locale_chaos
        && trimmed == rewind_core::prng::perturbation_caps::chaos_locale_for_seed(seed)
    {
        return DEFAULT_LOCALE;
    }
    trimmed
}

/// Reject perturbation flags the JVM runtime does not implement (dropping the ones only
/// `--all-deterministic` enabled), and chaos flags a user `--jvm-arg` would silently override.
fn check_jvm_perturbations(
    perturbations: &mut rewind_core::schema::PerturbationConfig,
    port_isolation: bool,
    all_deterministic: bool,
    jvm_args: &[String],
) -> Result<()> {
    rewind_core::prng::perturbation_caps::enforce_request_capabilities(
        perturbations,
        port_isolation,
        RuntimeKind::Jvm,
        all_deterministic,
    )?;
    let pinned = |prefix: &str| jvm_args.iter().find(|a| a.starts_with(prefix));
    if perturbations.tz_chaos {
        if let Some(arg) = pinned("-Duser.timezone=") {
            bail!("--tz-chaos conflicts with --jvm-arg {arg}: the pinned zone would override the seeded chaos zone");
        }
    }
    if perturbations.locale_chaos {
        if let Some(arg) = pinned("-Duser.language=").or_else(|| pinned("-Duser.country=")) {
            bail!("--locale-chaos conflicts with --jvm-arg {arg}: the pinned locale would override the seeded chaos locale");
        }
    }
    Ok(())
}

impl CliBackend for JvmBackend {
    fn tool_name(&self) -> &'static str {
        "rewindjvm"
    }

    fn resolve_for_check(
        &self,
        args: &CheckArgs,
        timeout_virtual_ns: u64,
    ) -> Result<ResolvedRunContext> {
        let work_dir = std::env::current_dir()?;
        self.resolve_for_check_in(args, timeout_virtual_ns, &work_dir)
    }

    fn resolve_for_existing(
        &self,
        record: &RunRecord,
    ) -> Result<(Box<dyn WorkerAdapter>, String, String)> {
        let ctx = self.resolve_for_existing_detailed(record)?;
        Ok((ctx.adapter, ctx.target_kind, ctx.preempt_on))
    }

    fn resolve_for_existing_detailed(&self, record: &RunRecord) -> Result<ExistingRunContext> {
        let work_dir = std::env::current_dir()?;
        self.resolve_for_existing_detailed_in(record, &work_dir)
    }
}

impl JvmBackend {
    fn resolve_for_check_in(
        &self,
        args: &CheckArgs,
        timeout_virtual_ns: u64,
        work_dir: &std::path::Path,
    ) -> Result<ResolvedRunContext> {
        if args.target.is_empty() {
            bail!("check requires a <TARGET> (e.g. dev.rewind.examples.CounterTest#testBuggy)");
        }
        // Fail fast, before any JVM/Gradle launch.
        let mut checked_perturbations = args.try_resolved_perturbations()?;
        check_jvm_perturbations(
            &mut checked_perturbations,
            args.port_isolation,
            args.all_deterministic,
            &self.extra.jvm_args,
        )?;
        let jdk_vendor = self.extra.jdk_vendor.map(Into::into);
        if let Some(version) = self.extra.jdk_version {
            validate_jdk_version(version)?;
        }
        // `REWIND_TARGET_BCI_SET` may also be a file path: canonicalize it
        // here too, so the worker's raw env forwarding never hands the agent a path.
        let env_bci = std::env::var("REWIND_TARGET_BCI_SET")
            .ok()
            .filter(|s| !s.trim().is_empty());
        let target_bci_wire = canonical_target_bci_set(
            args.perturbations
                .target_bci_set
                .as_deref()
                .or(env_bci.as_deref()),
        )?;
        let target = args.target.join(" ");
        let mut env_info = agent::discover_launch_at(
            work_dir,
            self.extra.cp.as_deref(),
            self.extra.agent_jar.as_deref(),
            jdk_vendor,
            self.extra.jdk_version,
            self.extra.gradle_task.as_deref(),
            &self.extra.jvm_args,
            args.target.first().map(String::as_str),
            agent::ProbeContext {
                no_cache: args.no_cache,
                gradle_args: self.extra.gradle_args.clone(),
                ..Default::default()
            },
        )?;
        let jdk_major = self
            .extra
            .jdk_version
            .or_else(|| worker::parse_java_major_version(&env_info.java_version))
            .or_else(|| {
                worker::read_jdk_release_version_string(&env_info.java_exe)
                    .as_deref()
                    .and_then(worker::parse_java_major_version)
            });
        append_wave2b_jvm_args(
            &mut env_info.jvm_args,
            &self.extra,
            target_bci_wire.as_deref(),
            jdk_major,
        );
        let env_summary_override = env_info
            .environment
            .iter()
            .rev()
            .find(|(k, _)| k == "REWIND_CLASS_SUMMARY_FILE")
            .map(|(_, v)| v.as_str());
        append_env_class_summary_file_arg(&mut env_info.jvm_args, env_summary_override);
        if !env_info.work_dir.as_os_str().is_empty() {
            env_info.jvm_args = agent::resolve_jvm_input_tokens_against_base(
                &env_info.jvm_args,
                &env_info.work_dir,
            );
        }

        let perturbations = checked_perturbations;
        if perturbations.shuffle_classpath {
            warn_on_differing_classpath_duplicates(&env_info.classpath_entries);
        }
        let effective_tz = last_jvm_sysprop(&env_info.jvm_args, "user.timezone")
            .unwrap_or(DEFAULT_TIMEZONE)
            .to_string();
        let effective_locale = non_default_locale_pair(
            last_jvm_sysprop(&env_info.jvm_args, "user.language"),
            last_jvm_sysprop(&env_info.jvm_args, "user.country"),
        )
        .unwrap_or_else(|| DEFAULT_LOCALE.to_string());
        let args_for_hash = jvm_args_for_inputs_hash(&env_info.jvm_args);
        let inputs_hash = fold_clock_epoch_ms_into_inputs_hash(
            hash_jvm_inputs_with_config_in(
                &env_info.agent_jar,
                &env_info.classpath_entries,
                &env_info.java_version,
                &target,
                args.max_steps,
                timeout_virtual_ns,
                &args_for_hash,
                DEFAULT_VIRTUAL_CPUS,
                &effective_tz,
                &effective_locale,
                &perturbations,
                Some(&env_info.work_dir),
            )?,
            perturbations.clock_epoch_ms,
        );

        let target_kind = if self.extra.junit {
            "junit".to_string()
        } else {
            "method".to_string()
        };

        let adapter = JvmWorker {
            java_exe: env_info.java_exe,
            agent_jar: env_info.agent_jar,
            classpath: env_info.classpath_string,
            jvm_args: env_info.jvm_args,
            environment: env_info.environment,
            junit_mode: self.extra.junit,
            work_dir: env_info.work_dir,
            classpath_already_shuffled: false,
        };

        Ok(ResolvedRunContext {
            runtime: RuntimeKind::Jvm,
            runtime_version: env_info.java_version,
            target,
            target_kind,
            preempt_on: "line".to_string(),
            inputs_hash,
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: effective_tz,
            locale: effective_locale,
            perturbations,
            adapter: Box::new(adapter),
        })
    }

    fn resolve_for_existing_detailed_in(
        &self,
        record: &RunRecord,
        work_dir: &std::path::Path,
    ) -> Result<ExistingRunContext> {
        let work_dir = work_dir.to_path_buf();

        // Recover java, agent_jar, classpath, jvm_args, junit_mode from recorded command unless overridden.
        let recorded = parse_recorded_command(&record.command);
        let rec_agent = recorded.agent;
        let rec_cp = recorded.classpath;
        let rec_junit = recorded.junit;
        let mut rec_jvm_args = recorded.jvm_args;
        // Strip worker-synthesized `-Duser.*` values emitted before `-Drewind.classpathOrigin=`,
        // while preserving user-pinned `--jvm-arg -Duser.*` after `-Drewind.classpathOrigin=`.
        if !rec_jvm_args.is_empty() && !recorded.explicit_user_tz_after_origin {
            if record.perturbations.tz_chaos {
                let chaos_tz =
                    rewind_core::prng::perturbation_caps::chaos_timezone_for_seed(record.seed);
                let expected = format!("-Duser.timezone={chaos_tz}");
                rec_jvm_args.retain(|a| a != &expected);
            }
            if record.perturbations.clock_epoch == Some(rewind_core::schema::ClockEpoch::Dst)
                && (record.timezone == rewind_core::prng::perturbation_caps::DST_TIMEZONE
                    || record.timezone.trim().is_empty()
                    || record.timezone == DEFAULT_TIMEZONE)
            {
                let expected = format!(
                    "-Duser.timezone={}",
                    rewind_core::prng::perturbation_caps::DST_TIMEZONE
                );
                rec_jvm_args.retain(|a| a != &expected);
            }
            if recorded.saw_classpath_origin
                && !record.timezone.trim().is_empty()
                && record.timezone != DEFAULT_TIMEZONE
            {
                let expected = format!("-Duser.timezone={}", record.timezone.trim());
                rec_jvm_args.retain(|a| a != &expected);
            }
        }
        if !rec_jvm_args.is_empty()
            && !recorded.explicit_user_locale_after_origin
            && record.perturbations.locale_chaos
        {
            let chaos_loc =
                rewind_core::prng::perturbation_caps::chaos_locale_for_seed(record.seed);
            let (cl, cc) = rewind_core::sweep_env::posix_locale_language_and_country(chaos_loc);
            let exp_l = format!("-Duser.language={cl}");
            let exp_c = format!("-Duser.country={cc}");
            rec_jvm_args.retain(|a| a != &exp_l && a != &exp_c);
        }

        let jdk_vendor = self.extra.jdk_vendor.map(Into::into);
        let jdk_version = self.extra.jdk_version;
        if let Some(version) = jdk_version {
            validate_jdk_version(version)?;
        }
        let agent_jar = if let Some(ref cli_jar) = self.extra.agent_jar {
            find_agent_jar(Some(cli_jar), &work_dir)?
        } else if let Some(ref rj) = rec_agent {
            if rj.is_file() {
                rj.clone()
            } else {
                find_agent_jar(None, &work_dir)?
            }
        } else {
            find_agent_jar(None, &work_dir)?
        };

        let recorded_task = rec_jvm_args
            .iter()
            .find_map(|arg| arg.strip_prefix("-Drewind.gradleTask="));
        let task = self.extra.gradle_task.as_deref().or(recorded_task);
        let overrides = if self.extra.gradle_task.is_none() {
            merge_recorded_and_cli_jvm_args(&rec_jvm_args, &self.extra.jvm_args)
        } else {
            self.extra.jvm_args.clone()
        };
        let probe_args = if self.extra.gradle_task.is_none()
            && task.is_some()
            && recorded.saw_classpath_origin
        {
            merge_recorded_and_cli_jvm_args(
                &recorded.cli_jvm_args_after_origin,
                &self.extra.jvm_args,
            )
        } else {
            overrides.clone()
        };
        let effective_rec_cp = rec_cp.as_deref().map(|raw| {
            if record.perturbations.shuffle_classpath {
                worker::unshuffle_classpath_for_seed_with_agent(
                    raw,
                    &agent_jar,
                    rec_agent.as_deref(),
                    record.seed,
                )
            } else {
                raw.to_string()
            }
        });
        let cp = self.extra.cp.as_deref().or_else(|| {
            if task.is_none() {
                effective_rec_cp.as_deref()
            } else {
                None
            }
        });
        let ambient_java_home_set = std::env::var_os("JAVA_HOME")
            .is_some_and(|v| !v.to_string_lossy().trim().is_empty());
        let recorded_java = recorded_java_executable(&record.command);
        // Resolve a requested JDK first so the Gradle probe runs under it too.
        let requested_java = if jdk_vendor.is_some() || jdk_version.is_some() {
            Some(resolve_cached_java_executable(jdk_vendor, jdk_version)?)
        } else {
            None
        };
        let probe_java_home = requested_java
            .as_deref()
            .and_then(agent::java_home_of)
            .or_else(|| {
                if !ambient_java_home_set {
                    recorded_java.as_deref().and_then(agent::java_home_of)
                } else {
                    None
                }
            });
        let ctx = agent::ProbeContext {
            task_required: self.extra.gradle_task.is_some(),
            java_home: probe_java_home,
            gradle_args: self.extra.gradle_args.clone(),
            ..Default::default()
        };
        let (mut classpath_entries, mut classpath, meta) = agent::resolve_launch(
            cp,
            &agent_jar,
            &work_dir,
            task,
            &probe_args,
            Some(record.target.as_str()),
            &ctx,
        )?;
        let effective_work_dir = meta.working_dir.clone().unwrap_or_else(|| work_dir.clone());
        let mut used_recorded_cp = false;
        if meta.classpath.is_empty() && self.extra.gradle_task.is_none() && self.extra.cp.is_none()
        {
            if let Some(cp) = effective_rec_cp {
                let raw_entries: Vec<PathBuf> = std::env::split_paths(&cp)
                    .filter(|p| !p.as_os_str().is_empty())
                    .collect();
                let resolved_entries = agent::resolve_classpath_entries_against_base(
                    &raw_entries,
                    &effective_work_dir,
                );
                classpath = std::env::join_paths(&resolved_entries)
                    .map(|os| os.to_string_lossy().into_owned())
                    .unwrap_or(cp);
                let agent_canon =
                    std::fs::canonicalize(&agent_jar).unwrap_or_else(|_| agent_jar.clone());
                let rec_agent_canon = rec_agent
                    .as_deref()
                    .map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()));
                classpath_entries = resolved_entries
                    .into_iter()
                    .filter(|p| {
                        let c = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
                        c != agent_canon && rec_agent_canon.as_ref().is_none_or(|ra| &c != ra)
                    })
                    .collect();
                used_recorded_cp = true;
            }
        }
        let java_exe = if let Some(java) = requested_java {
            java
        } else if !ambient_java_home_set {
            recorded_java
                .or_else(|| meta.java_executable.filter(|p| p.is_file()))
                .map(Ok)
                .unwrap_or_else(find_java_executable)?
        } else {
            meta.java_executable
                .filter(|p| p.is_file())
                .or(recorded_java)
                .map(Ok)
                .unwrap_or_else(find_java_executable)?
        };
        let resolved_java_version =
            agent::query_java_version(&java_exe).unwrap_or_else(|_| record.runtime_version.clone());
        let junit_mode =
            self.extra.junit || record.target_kind().map_or(rec_junit, |k| k == "junit");
        let mut jvm_args = meta.jvm_args;
        if used_recorded_cp {
            jvm_args = overrides;
            jvm_args.push("-Drewind.classpathOrigin=recorded".to_string());
            if let Some(task) = recorded_task {
                if !jvm_args.iter().any(|a| a.starts_with("-Drewind.gradleTask=")) {
                    jvm_args.push(format!("-Drewind.gradleTask={task}"));
                }
            }
        }
        let jdk_major = jdk_version
            .or_else(|| {
                worker::read_jdk_release_version_string(&java_exe)
                    .as_deref()
                    .and_then(worker::parse_java_major_version)
            })
            .or_else(|| worker::parse_java_major_version(&record.runtime_version));
        append_wave2b_jvm_args(&mut jvm_args, &self.extra, None, jdk_major);
        append_env_class_summary_file_arg(
            &mut jvm_args,
            meta.environment
                .get("REWIND_CLASS_SUMMARY_FILE")
                .map(String::as_str),
        );
        let work_dir = effective_work_dir;
        if !work_dir.as_os_str().is_empty() {
            jvm_args = agent::resolve_jvm_input_tokens_against_base(&jvm_args, &work_dir);
        }

        let target_kind = if junit_mode {
            "junit".to_string()
        } else {
            "method".to_string()
        };

        let effective_vcpus = if record.virtual_cpus == 0 {
            DEFAULT_VIRTUAL_CPUS
        } else {
            record.virtual_cpus
        };
        let cli_pinned_tz = last_jvm_sysprop(&self.extra.jvm_args, "user.timezone");
        let effective_tz = cli_pinned_tz.unwrap_or_else(|| {
            normalized_jvm_timezone_for_hash(&record.timezone, &record.perturbations, record.seed)
        });
        let cli_pinned_locale = non_default_locale_pair(
            last_jvm_sysprop(&self.extra.jvm_args, "user.language"),
            last_jvm_sysprop(&self.extra.jvm_args, "user.country"),
        );
        let effective_locale_owned = cli_pinned_locale.unwrap_or_else(|| {
            normalized_jvm_locale_for_hash(&record.locale, &record.perturbations, record.seed)
                .to_string()
        });
        let args_for_hash = jvm_args_for_inputs_hash(&jvm_args);
        let recomputed_inputs_hash = hash_jvm_inputs_with_config_in(
            &agent_jar,
            &classpath_entries,
            &resolved_java_version,
            &record.target,
            record.max_steps,
            record.timeout_virtual_ns,
            &args_for_hash,
            effective_vcpus,
            effective_tz,
            &effective_locale_owned,
            &record.perturbations,
            Some(&work_dir),
        )
        .ok()
        .map(|h| fold_clock_epoch_ms_into_inputs_hash(h, record.perturbations.clock_epoch_ms));

        let adapter = JvmWorker {
            java_exe,
            agent_jar,
            classpath,
            jvm_args,
            junit_mode,
            environment: meta.environment.into_iter().collect(),
            work_dir,
            classpath_already_shuffled: false,
        };

        Ok(ExistingRunContext {
            adapter: Box::new(adapter),
            target_kind,
            preempt_on: record.preempt_on().unwrap_or("line").to_string(),
            inputs_hash: recomputed_inputs_hash,
            runtime_version: Some(resolved_java_version),
        })
    }
}

pub(crate) fn recorded_java_executable(command: &[String]) -> Option<PathBuf> {
    let (inner, _) = rewind_core::runner::strip_netns_command_wrapper(command);
    inner
        .first()
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && p.is_file())
}

pub fn merge_recorded_and_cli_jvm_args(recorded: &[String], cli_extra: &[String]) -> Vec<String> {
    let mut merged: Vec<String> = recorded
        .iter()
        .filter(|a| {
            !a.starts_with("-Drewind.gradleTask=") && !a.starts_with("-Drewind.classpathOrigin=")
        })
        .cloned()
        .collect();

    let mut idx = 0;
    while idx < cli_extra.len() {
        let arg = &cli_extra[idx];
        if agent::is_two_token_jvm_flag(arg) && idx + 1 < cli_extra.len() {
            let val = &cli_extra[idx + 1];
            if !merged.windows(2).any(|w| w[0] == *arg && w[1] == *val) {
                merged.push(arg.clone());
                merged.push(val.clone());
            }
            idx += 2;
            continue;
        }
        if let Some(eq) = arg.starts_with("-D").then(|| arg.find('=')).flatten() {
            let key_prefix = &arg[..=eq];
            merged.retain(|existing| !existing.starts_with(key_prefix));
        } else if arg.starts_with("-Xmx") || arg.starts_with("-Xms") || arg.starts_with("-Xss") {
            let prefix = &arg[..4];
            merged.retain(|existing| !existing.starts_with(prefix));
        } else if merged.contains(arg) {
            merged.retain(|existing| existing != arg);
        }
        merged.push(arg.clone());
        idx += 1;
    }

    merged
}

struct RecordedJvmArgs {
    agent: Option<PathBuf>,
    classpath: Option<String>,
    junit: bool,
    jvm_args: Vec<String>,
    cli_jvm_args_after_origin: Vec<String>,
    saw_classpath_origin: bool,
    explicit_user_tz_after_origin: bool,
    explicit_user_locale_after_origin: bool,
}

fn legacy_cp_contains_jar(cp: Option<&str>, jar_path: &Path) -> bool {
    let Some(cp) = cp else {
        return false;
    };
    let jar_file = jar_path.file_name();
    std::env::split_paths(cp)
        .any(|entry| entry == jar_path || (jar_file.is_some() && entry.file_name() == jar_file))
}

fn parse_recorded_command(command: &[String]) -> RecordedJvmArgs {
    let (inner, _) = rewind_core::runner::strip_netns_command_wrapper(command);
    let mut rec_agent: Option<PathBuf> = None;
    let mut rec_cp: Option<String> = None;
    let mut rec_junit = false;
    let mut rec_jvm_args: Vec<String> = Vec::new();
    let mut cli_jvm_args_after_origin: Vec<String> = Vec::new();
    let mut saw_classpath_origin = false;
    let mut explicit_user_tz_after_origin = false;
    let mut explicit_user_locale_after_origin = false;
    let mut saw_post_agent_flag = false;
    let mut skipped_auto_bb = false;

    let pre_main_args: &[String] = match inner
        .iter()
        .skip(1)
        .position(|a| a == "dev.rewind.agent.RewindRunner")
    {
        Some(pos) => &inner[1..1 + pos],
        None => inner.get(1..).unwrap_or(&[]),
    };
    let has_auto_bb_marker = pre_main_args
        .iter()
        .any(|a| a == "-Drewind.autoByteBuddyAgent=true");
    let mut pre_scanned_cp: Option<String> = None;
    {
        let mut cp_iter = pre_main_args.iter();
        while let Some(a) = cp_iter.next() {
            if rewind_core::runner::is_rewind_argfile_token(a) {
                pre_scanned_cp = worker::recorded_classpath(a);
            } else if a == "-cp" || a == "-classpath" {
                if let Some(cp_val) = cp_iter.next() {
                    pre_scanned_cp = Some(cp_val.clone());
                }
            }
        }
    }

    let mut iter = inner.iter().skip(1).peekable();
    while let Some(arg) = iter.next() {
        if arg.starts_with("-javaagent:") {
            if let Some(jar_path) =
                rewind_core::runner::javaagent_jar_path(arg).map(PathBuf::from)
            {
                let is_byte_buddy = jar_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(worker::is_byte_buddy_agent_jar_name);
                let has_agent_opts = arg
                    .strip_prefix("-javaagent:")
                    .is_some_and(|rest| rest.contains('='));
                let is_auto_injected_bb = is_byte_buddy
                    && rec_agent.is_some()
                    && !skipped_auto_bb
                    && !saw_post_agent_flag
                    && !saw_classpath_origin
                    && !has_agent_opts
                    && (has_auto_bb_marker
                        || legacy_cp_contains_jar(pre_scanned_cp.as_deref(), &jar_path));
                if is_auto_injected_bb {
                    // Skip auto-added byte-buddy-agent so replay/fork do not lose or duplicate
                    // the primary Rewind agent JAR (`JvmWorker::build_command` re-adds it on JDK 21+).
                    skipped_auto_bb = true;
                } else if is_byte_buddy {
                    rec_jvm_args.push(arg.clone());
                    if saw_classpath_origin {
                        cli_jvm_args_after_origin.push(arg.clone());
                    }
                    if rec_agent.is_some() {
                        saw_post_agent_flag = true;
                    }
                } else if rec_agent.is_none() {
                    rec_agent = Some(jar_path);
                } else {
                    rec_jvm_args.push(arg.clone());
                    if saw_classpath_origin {
                        cli_jvm_args_after_origin.push(arg.clone());
                    }
                    saw_post_agent_flag = true;
                }
            } else {
                rec_jvm_args.push(arg.clone());
                if saw_classpath_origin {
                    cli_jvm_args_after_origin.push(arg.clone());
                }
                if rec_agent.is_some() {
                    saw_post_agent_flag = true;
                }
            }
        } else if rewind_core::runner::is_rewind_argfile_token(arg) {
            rec_cp = worker::recorded_classpath(arg);
            if rec_agent.is_some() {
                saw_post_agent_flag = true;
            }
        } else if arg == "-cp" || arg == "-classpath" {
            if let Some(cp_val) = iter.next() {
                rec_cp = Some(cp_val.clone());
            }
            if rec_agent.is_some() {
                saw_post_agent_flag = true;
            }
        } else if arg == "-Drewind.junit=true" {
            rec_junit = true;
            if rec_agent.is_some() {
                saw_post_agent_flag = true;
            }
        } else if arg.starts_with("-Drewind.classpathOrigin=") {
            saw_classpath_origin = true;
            rec_jvm_args.push(arg.clone());
            if rec_agent.is_some() {
                saw_post_agent_flag = true;
            }
        } else if arg.starts_with("-Duser.timezone=") {
            if saw_classpath_origin {
                explicit_user_tz_after_origin = true;
                rec_jvm_args.push(arg.clone());
                cli_jvm_args_after_origin.push(arg.clone());
            } else if arg != "-Duser.timezone=UTC" && arg != "-Duser.timezone=" {
                rec_jvm_args.push(arg.clone());
            }
            if rec_agent.is_some() {
                saw_post_agent_flag = true;
            }
        } else if arg.starts_with("-Duser.language=") || arg.starts_with("-Duser.country=") {
            if saw_classpath_origin {
                explicit_user_locale_after_origin = true;
                rec_jvm_args.push(arg.clone());
                cli_jvm_args_after_origin.push(arg.clone());
            } else if arg != "-Duser.language=" && arg != "-Duser.country=" {
                rec_jvm_args.push(arg.clone());
            }
            if rec_agent.is_some() {
                saw_post_agent_flag = true;
            }
        } else if arg == "-Drewind.autoByteBuddyAgent=true"
            || arg.starts_with("-Drewind.granularity=")
            || arg == "-XX:TieredStopAtLevel=1"
            || arg == "-XX:+TieredCompilation"
            || arg == "-XX:+UseSerialGC"
            || arg == "-XX:-UsePerfData"
        {
            // Forwarded from RunRequest or injected as defaults by JvmWorker::build_command.
            if rec_agent.is_some() {
                saw_post_agent_flag = true;
            }
        } else if arg == "dev.rewind.agent.RewindRunner" {
            break;
        } else {
            rec_jvm_args.push(arg.clone());
            if saw_classpath_origin {
                cli_jvm_args_after_origin.push(arg.clone());
            }
            if rec_agent.is_some() {
                saw_post_agent_flag = true;
            }
        }
    }

    RecordedJvmArgs {
        agent: rec_agent,
        classpath: rec_cp,
        junit: rec_junit,
        jvm_args: rec_jvm_args,
        cli_jvm_args_after_origin,
        saw_classpath_origin,
        explicit_user_tz_after_origin,
        explicit_user_locale_after_origin,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rewind_core::hash::hash_jvm_inputs_with_config;

    #[test]
    fn parse_recorded_command_skips_default_flags_and_preserves_overrides() {
        let cmd = vec![
            "/usr/bin/java".to_string(),
            "-javaagent:/opt/rewind-agent-all.jar".to_string(),
            "-Drewind.junit=true".to_string(),
            "-Drewind.granularity=full".to_string(),
            "-XX:TieredStopAtLevel=1".to_string(),
            "-XX:+UseSerialGC".to_string(),
            "-XX:-UsePerfData".to_string(),
            "-Duser.timezone=UTC".to_string(),
            "-Duser.language=".to_string(),
            "-Duser.country=".to_string(),
            "-Xmx512m".to_string(),
            "-cp".to_string(),
            "/tmp/classes".to_string(),
            "dev.rewind.agent.RewindRunner".to_string(),
            "--server".to_string(),
        ];
        let parsed = parse_recorded_command(&cmd);
        assert_eq!(parsed.agent, Some(PathBuf::from("/opt/rewind-agent-all.jar")));
        assert_eq!(parsed.classpath.as_deref(), Some("/tmp/classes"));
        assert!(parsed.junit);
        assert_eq!(parsed.jvm_args, vec!["-Xmx512m"]);

        let override_cmd = vec![
            "/usr/bin/java".to_string(),
            "-javaagent:/opt/rewind-agent-all.jar".to_string(),
            "-Drewind.granularity=sync".to_string(),
            "-XX:-UsePerfData".to_string(),
            "-XX:+UseG1GC".to_string(),
            "-XX:TieredStopAtLevel=4".to_string(),
            "-cp".to_string(),
            "/tmp/classes".to_string(),
            "dev.rewind.agent.RewindRunner".to_string(),
        ];
        let parsed_override = parse_recorded_command(&override_cmd);
        assert_eq!(
            parsed_override.jvm_args,
            vec!["-XX:+UseG1GC", "-XX:TieredStopAtLevel=4"]
        );
    }

    #[test]
    fn parse_recorded_command_preserves_rewind_agent_when_byte_buddy_agent_follows() {
        let cmd = vec![
            "/usr/lib/jvm/jdk-21/bin/java".to_string(),
            "-javaagent:/opt/rewind-agent-all.jar".to_string(),
            "-javaagent:/m2/byte-buddy-agent-1.14.17.jar".to_string(),
            "-Drewind.granularity=full".to_string(),
            "-Xmx512m".to_string(),
            "-cp".to_string(),
            "/tmp/classes:/m2/byte-buddy-agent-1.14.17.jar".to_string(),
            "dev.rewind.agent.RewindRunner".to_string(),
        ];
        let parsed = parse_recorded_command(&cmd);
        assert_eq!(parsed.agent, Some(PathBuf::from("/opt/rewind-agent-all.jar")));
        assert_eq!(parsed.jvm_args, vec!["-Xmx512m"]);
        assert_eq!(
            parsed.classpath.as_deref(),
            Some("/tmp/classes:/m2/byte-buddy-agent-1.14.17.jar")
        );
    }

    #[test]
    fn strip_netns_wrapper_allows_java_exe_and_jvm_arg_recovery() {
        let dir = crate::agent::tests::TestTempDir::new("strip-netns");
        let fake_java = dir.path().join("java");
        std::fs::write(&fake_java, b"#!/bin/sh\n").unwrap();
        let wrapped = vec![
            "unshare".to_string(),
            "-rn".to_string(),
            "sh".to_string(),
            "-c".to_string(),
            "ip link set lo up || true; exec \"$@\"".to_string(),
            "_".to_string(),
            fake_java.to_string_lossy().into_owned(),
            "-javaagent:/opt/rewind-agent-all.jar".to_string(),
            "-Drewind.junit=true".to_string(),
            "-Xmx256m".to_string(),
            "-cp".to_string(),
            "/tmp/classes".to_string(),
            "dev.rewind.agent.RewindRunner".to_string(),
        ];
        assert_eq!(recorded_java_executable(&wrapped), Some(fake_java));
        let parsed = parse_recorded_command(&wrapped);
        assert_eq!(parsed.agent, Some(PathBuf::from("/opt/rewind-agent-all.jar")));
        assert!(parsed.junit);
        assert_eq!(parsed.classpath.as_deref(), Some("/tmp/classes"));
        assert_eq!(parsed.jvm_args, vec!["-Xmx256m"]);
    }

    #[test]
    fn detect_jvm_classpath_duplicates_and_formats_warning_for_differing_bytes() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "rewindjvm_cp_dup_{}_{}",
            std::process::id(),
            unique
        ));
        let dir_a = root.join("cp_a");
        let dir_b = root.join("cp_b");
        std::fs::create_dir_all(dir_a.join("pkg")).unwrap();
        std::fs::create_dir_all(dir_b.join("pkg")).unwrap();

        std::fs::write(dir_a.join("pkg/Same.class"), b"\xCA\xFE\xBA\xBEsame").unwrap();
        std::fs::write(dir_b.join("pkg/Same.class"), b"\xCA\xFE\xBA\xBEsame").unwrap();
        std::fs::write(dir_a.join("pkg/Diff.class"), b"\xCA\xFE\xBA\xBEv1").unwrap();
        std::fs::write(dir_b.join("pkg/Diff.class"), b"\xCA\xFE\xBA\xBEv2").unwrap();

        let dups = detect_jvm_classpath_duplicates(&[dir_a.clone(), dir_b.clone()]).unwrap();
        assert_eq!(dups.len(), 2);

        let warn = format_duplicate_classpath_warning(&dups)
            .expect("differing duplicate bytes must produce a warning");
        assert!(warn.contains("pkg/Diff.class"));
        assert!(!warn.contains("pkg/Same.class"));
        assert!(warn.contains("1 duplicate classpath resource(s)"));

        let same_only: Vec<ClasspathDuplicate> =
            dups.into_iter().filter(|d| !d.bytes_differ).collect();
        assert!(format_duplicate_classpath_warning(&same_only).is_none());

        let _ = std::fs::remove_dir_all(&root);
    }

    fn dummy_run_request(target: &str) -> rewind_core::runner::RunRequest {
        rewind_core::runner::RunRequest {
            runtime: RuntimeKind::Jvm,
            target: target.to_string(),
            mode: rewind_core::runner::RunMode::Check,
            strategy: rewind_core::schema::StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 1_000_000,
            debug: false,
            inputs_hash: "h".to_string(),
            runtime_version: "21".to_string(),
            unmanaged_block_ms: 2000,
            target_kind: "method".to_string(),
            preempt_on: "line".to_string(),
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".to_string(),
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
            perturbations: Default::default(),
            pct_horizon: None,
            conflict_sites: Vec::new(),
            first_concurrent_step: None,
            last_concurrent_step: None,
            pass_fast: false,
            no_cache: false,
            wall_timeout_ms: 10_000,
            forced_step: None,
            forced_tid: None,
            record_branch_points: false,
            port_isolation: false,
            port_range_base: None,
            port_range_size: None,
            netns: false,
            snapshot: rewind_core::snapshot::SnapshotRunConfig::default(),
            no_warm_pool: false,
        }
    }

    fn dummy_run_record(java_exe: &std::path::Path, agent_jar: &std::path::Path) -> RunRecord {
        RunRecord {
            format_version: 1,
            run_id: "run-1".to_string(),
            runtime: RuntimeKind::Jvm,
            runtime_version: "17.0.99".to_string(),
            target: "dev.rewind.Example#test".to_string(),
            command: vec![
                java_exe.to_string_lossy().into_owned(),
                format!("-javaagent:{}", agent_jar.display()),
                "-cp".to_string(),
                ".".to_string(),
                "dev.rewind.agent.RewindRunner".to_string(),
            ],
            inputs_hash: "h".to_string(),
            strategy: rewind_core::schema::StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 1_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status: rewind_core::schema::RunStatus::Pass,
            exit_code: 0,
            steps: 10,
            virtual_time_ns: 100,
            event_count: 10,
            event_hash: "eh".to_string(),
            failure: None,
            started_at_utc: "2026-01-01T00:00:00Z".to_string(),
            duration_ms: 1,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".to_string(),
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
            replayable: Some(true),
            unmanaged_threads_observed: None,
            unmanaged_thread_names: None,
            target_reached: Some(true),
            target_name: None,
            target_entry: None,
            assertion_entry: None,
            causal_boundary_reached: None,
            valid_completion: None,
            first_blocker: None,
            fault_telemetry: None,
            perturbation_induced: None,
            perturbation_kind: None,
            signature_matched: None,
            matched_signature: None,
            perturbations: Default::default(),
        }
    }

    #[test]
    fn cli_jdk_vendor_parses_all_variants_and_converts_to_core_vendor() {
        let cases = [
            ("temurin", CliJdkVendor::Temurin, JdkVendor::Temurin),
            ("zulu", CliJdkVendor::Zulu, JdkVendor::Zulu),
            ("zulu-crac", CliJdkVendor::ZuluCrac, JdkVendor::ZuluCrac),
            ("microsoft", CliJdkVendor::Microsoft, JdkVendor::Microsoft),
            ("corretto", CliJdkVendor::Corretto, JdkVendor::Corretto),
            ("openjdk", CliJdkVendor::Openjdk, JdkVendor::Openjdk),
        ];
        for (cli_name, cli_val, core_val) in cases {
            let parsed = CliJdkVendor::from_str(cli_name, true).unwrap();
            assert_eq!(parsed, cli_val);
            assert_eq!(JdkVendor::from(parsed), core_val);
        }
    }

    #[test]
    fn jvm_cli_extra_parses_jdk_vendor_and_version_flags() {
        use clap::Parser;
        use rewind_cli_common::cli::{CliCommand, RewindCli};

        let default_cli =
            RewindCli::<JvmCliExtra>::try_parse_from(["rewindjvm", "check", "Example#test"])
                .unwrap();
        assert_eq!(default_cli.extra.jdk_vendor, None);
        assert_eq!(default_cli.extra.jdk_version, None);

        let custom_cli = RewindCli::<JvmCliExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--jdk-vendor",
            "zulu-crac",
            "--jdk-version",
            "21",
            "Example#test",
        ])
        .unwrap();
        assert_eq!(custom_cli.extra.jdk_vendor, Some(CliJdkVendor::ZuluCrac));
        assert_eq!(custom_cli.extra.jdk_version, Some(21));
        assert!(matches!(custom_cli.command, CliCommand::Check(_)));
    }

    #[test]
    fn existing_run_recovers_gradle_task_and_honors_override() {
        let dir = agent::tests::TestTempDir::new("recorded-gradle");
        let jar = dir.path().join("agent.jar");
        std::fs::write(&jar, []).unwrap();
        let mut record = dummy_run_record(&jar, &jar);
        record.command.insert(2, "-Drewind.gradleTask=:sub:test".into());
        record.set_target_kind(Some("junit".into()));
        record.set_preempt_on(Some("sync".into()));
        // An explicit --gradle-task that cannot be probed (no Gradle build here) is an error, not
        // a silent heuristic classpath stamped with that task.
        let explicit = JvmBackend {
            extra: JvmCliExtra {
                gradle_task: Some(":next:test".into()),
                ..Default::default()
            },
        };
        let err = explicit.resolve_for_existing(&record).err().unwrap().to_string();
        assert!(err.contains("--gradle-task :next:test"), "{err}");
        // The recorded task is kept with the recorded classpath it was probed for.
        for (task, expected) in [(None, ":sub:test")] {
            let backend = JvmBackend {
                extra: JvmCliExtra {
                    gradle_task: task.map(str::to_owned),
                    ..Default::default()
                },
            };
            let (worker, kind, policy) = backend.resolve_for_existing(&record).unwrap();
            assert_eq!(kind, "junit");
            assert_eq!(policy, "sync");
            let cmd = worker
                .build_command(&dummy_run_request(&record.target), dir.path(), dir.path())
                .unwrap();
            let tasks: Vec<_> = cmd
                .args
                .iter()
                .filter_map(|arg| arg.strip_prefix("-Drewind.gradleTask="))
                .collect();
            assert_eq!(tasks, [expected]);
        }
    }

    #[test]
    fn jvm_cli_extra_parses_gradle_task_flag_and_defaults_to_none() {
        use clap::Parser;
        use rewind_cli_common::cli::{CliCommand, RewindCli};

        assert_eq!(JvmCliExtra::default().gradle_task, None);

        let default_cli =
            RewindCli::<JvmCliExtra>::try_parse_from(["rewindjvm", "check", "Example#test"])
                .unwrap();
        assert_eq!(default_cli.extra.gradle_task, None);

        let custom_cli = RewindCli::<JvmCliExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--gradle-task",
            ":app:integrationTest",
            "Example#test",
        ])
        .unwrap();
        assert_eq!(
            custom_cli.extra.gradle_task.as_deref(),
            Some(":app:integrationTest")
        );
        assert!(matches!(custom_cli.command, CliCommand::Check(_)));
    }

    #[test]
    fn jvm_backend_resolve_for_check_and_existing_handle_toolchain_selection() {
        use crate::agent::tests::{
            write_cached_jdk_stub, write_executable_java_stub, write_fake_file, EnvVarGuard,
            TestTempDir,
        };
        use clap::Parser;
        use rewind_cli_common::cli::{CliCommand, RewindCli};

        let env_guard = EnvVarGuard::acquire(&[
            "REWIND_TOOLCHAINS_DIR",
            "REWIND_HOME",
            "REWIND_AGENT_JAR",
            "JAVA_HOME",
        ]);
        let root = TestTempDir::new("backend-toolchain");

        let default_java_home = root.path().join("system_jdk");
        let default_java = default_java_home.join("bin/java");
        write_executable_java_stub(&default_java, "17.0.99");

        let toolchains_dir = root.path().join("toolchains");
        let cached_temurin21 =
            write_cached_jdk_stub(&toolchains_dir, JdkVendor::Temurin, 21, false, "21.0.55");

        let fake_agent = root.path().join("agent.jar");
        write_fake_file(&fake_agent, b"PK\x03\x04agent");

        env_guard.set("JAVA_HOME", &default_java_home);
        env_guard.set("REWIND_TOOLCHAINS_DIR", &toolchains_dir);
        env_guard.remove("REWIND_AGENT_JAR");

        let parse_check = |extra: &[&str]| {
            let mut argv = vec!["rewindjvm", "check"];
            argv.extend_from_slice(extra);
            argv.push("dev.rewind.Example#test");
            let cli = RewindCli::<JvmCliExtra>::try_parse_from(argv).unwrap();
            let CliCommand::Check(check_args) = cli.command else {
                unreachable!();
            };
            (cli.extra, check_args)
        };

        let dummy_req = dummy_run_request("dev.rewind.Example#test");

        // 1. Default resolve_for_check uses JAVA_HOME when jdk flags are omitted.
        let (mut extra_default, check_default) = parse_check(&[]);
        extra_default.cp = Some(".".to_string());
        extra_default.agent_jar = Some(fake_agent.clone());
        let ctx_default = JvmBackend {
            extra: extra_default.clone(),
        }
        .resolve_for_check(&check_default, 1_000_000)
        .unwrap();
        assert_eq!(ctx_default.runtime_version, "17.0.99");
        let cmd_default = ctx_default
            .adapter
            .build_command(&dummy_req, root.path(), &root.path().join("cfg.json"))
            .unwrap();
        assert_eq!(cmd_default.program, default_java.to_string_lossy());

        // 2. resolve_for_check with --jdk-vendor/--jdk-version uses cached toolchain.
        let (mut extra_cached, check_cached) =
            parse_check(&["--jdk-vendor", "temurin", "--jdk-version", "21"]);
        extra_cached.cp = Some(".".to_string());
        extra_cached.agent_jar = Some(fake_agent.clone());
        let ctx_cached = JvmBackend {
            extra: extra_cached.clone(),
        }
        .resolve_for_check(&check_cached, 1_000_000)
        .unwrap();
        assert_eq!(ctx_cached.runtime_version, "21.0.55");
        let cmd_cached = ctx_cached
            .adapter
            .build_command(&dummy_req, root.path(), &root.path().join("cfg.json"))
            .unwrap();
        assert_eq!(cmd_cached.program, cached_temurin21.to_string_lossy());

        // 3. resolve_for_check rejects unsupported JDK major version.
        let (mut extra_bad_ver, check_bad_ver) = parse_check(&["--jdk-version", "16"]);
        extra_bad_ver.cp = Some(".".to_string());
        extra_bad_ver.agent_jar = Some(fake_agent.clone());
        let bad_ver_err = JvmBackend {
            extra: extra_bad_ver,
        }
        .resolve_for_check(&check_bad_ver, 1_000_000)
        .err()
        .expect("unsupported version must error")
        .to_string();
        assert!(bad_ver_err.contains("unsupported JDK version 16"));

        // 4. resolve_for_check gives actionable rewind jdk-fetch error when cached JDK is absent.
        let (mut extra_missing, check_missing) =
            parse_check(&["--jdk-vendor", "microsoft", "--jdk-version", "21"]);
        extra_missing.cp = Some(".".to_string());
        extra_missing.agent_jar = Some(fake_agent.clone());
        let missing_err = JvmBackend {
            extra: extra_missing,
        }
        .resolve_for_check(&check_missing, 1_000_000)
        .err()
        .expect("missing cached toolchain must error")
        .to_string();
        assert!(missing_err.contains("rewind setup jdk --vendor microsoft --version 21"));

        // 5. resolve_for_existing preserves recorded java_exe by default and overrides with flags.
        let record = dummy_run_record(&default_java, &fake_agent);
        let (adapter_rec, _, _) = JvmBackend {
            extra: extra_default,
        }
        .resolve_for_existing(&record)
        .unwrap();
        let cmd_rec = adapter_rec
            .build_command(&dummy_req, root.path(), &root.path().join("cfg.json"))
            .unwrap();
        assert_eq!(cmd_rec.program, default_java.to_string_lossy());

        let (adapter_overridden, _, _) = JvmBackend {
            extra: extra_cached,
        }
        .resolve_for_existing(&record)
        .unwrap();
        let cmd_overridden = adapter_overridden
            .build_command(&dummy_req, root.path(), &root.path().join("cfg.json"))
            .unwrap();
        assert_eq!(cmd_overridden.program, cached_temurin21.to_string_lossy());
    }

    #[test]
    fn jvm_cli_extra_parses_wave2b_flags() {
        use clap::Parser;
        use rewind_cli_common::cli::{CliCommand, RewindCli};

        let def = JvmCliExtra::default();
        assert_eq!(def.class_summary_file, None);
        assert!(!def.static_undo_log);
        assert_eq!(def.jar_cache_dir, None);
        assert_eq!(def.aot_cache, None);

        let cli = RewindCli::<JvmCliExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--class-summary-file",
            "/tmp/summaries.bin",
            "--target-bci-set",
            "Foo#bar:10,20",
            "--static-undo-log",
            "--jar-cache-dir",
            "/tmp/jar-cache",
            "--aot-cache",
            "/tmp/app.aot",
            "Example#test",
        ])
        .unwrap();
        assert_eq!(
            cli.extra.class_summary_file,
            Some(PathBuf::from("/tmp/summaries.bin"))
        );
        assert!(cli.extra.static_undo_log);
        assert_eq!(
            cli.extra.jar_cache_dir,
            Some(PathBuf::from("/tmp/jar-cache"))
        );
        assert_eq!(cli.extra.aot_cache, Some(PathBuf::from("/tmp/app.aot")));
        match cli.command {
            CliCommand::Check(check_args) => {
                assert_eq!(
                    check_args.perturbations.target_bci_set.as_deref(),
                    Some("Foo#bar:10,20")
                );
            }
            other => panic!("expected Check command, got {other:?}"),
        }
    }

    #[test]
    fn parse_recorded_command_skips_injected_tiered_compilation() {
        let cmd = vec![
            "/usr/bin/java".to_string(),
            "-javaagent:/opt/rewind-agent-all.jar".to_string(),
            "-Drewind.granularity=full".to_string(),
            "-XX:+TieredCompilation".to_string(),
            "-XX:+UseSerialGC".to_string(),
            "-XX:-UsePerfData".to_string(),
            "-Xmx512m".to_string(),
            "-cp".to_string(),
            "/tmp/classes".to_string(),
            "dev.rewind.agent.RewindRunner".to_string(),
            "--server".to_string(),
        ];
        let parsed = parse_recorded_command(&cmd);
        assert_eq!(parsed.jvm_args, vec!["-Xmx512m"]);
    }

    #[test]
    fn append_wave2b_jvm_args_forwards_flags_without_duplicating_existing() {
        let extra = JvmCliExtra {
            class_summary_file: Some(PathBuf::from("/tmp/summaries.bin")),
            static_undo_log: true,
            jar_cache_dir: Some(PathBuf::from("/tmp/jar-cache")),
            aot_cache: Some(PathBuf::from("/tmp/app.aot")),
            ..Default::default()
        };

        let mut args25 = Vec::new();
        append_wave2b_jvm_args(&mut args25, &extra, Some("Foo#bar:10,20"), Some(25));
        assert_eq!(
            args25,
            vec![
                "-Drewind.classSummaryFile=/tmp/summaries.bin",
                "-Drewind.targetBciSet=Foo#bar:10,20",
                "-Drewind.staticUndoLog=true",
                "-Drewind.jarCacheDir=/tmp/jar-cache",
                "-XX:AOTCache=/tmp/app.aot",
            ]
        );

        let mut args21 = Vec::new();
        append_wave2b_jvm_args(&mut args21, &extra, Some("Foo#bar:10,20"), Some(21));
        assert!(args21.contains(&"-XX:SharedArchiveFile=/tmp/app.aot".to_string()));

        let mut args17 = Vec::new();
        append_wave2b_jvm_args(&mut args17, &extra, Some("Foo#bar:10,20"), Some(17));
        assert!(!args17
            .iter()
            .any(|a| a.starts_with("-XX:AOTCache=") || a.starts_with("-XX:SharedArchiveFile=")));

        let mut existing = vec![
            "-Drewind.classSummaryFile=/custom/s.bin".to_string(),
            "-Drewind.targetBciSet=Custom#m:1".to_string(),
            "-Drewind.staticUndoLog=false".to_string(),
            "-Drewind.jarCacheDir=/custom/j".to_string(),
            "-XX:SharedArchiveFile=/custom/c.jsa".to_string(),
        ];
        let snapshot = existing.clone();
        append_wave2b_jvm_args(&mut existing, &extra, Some("Foo#bar:10,20"), Some(25));
        assert_eq!(existing, snapshot);
    }

    #[test]
    fn target_bci_set_is_canonicalized_before_reaching_the_jvm() {
        const WIRE: &str = r#"[{"className":"seed/bad/JsonLike","methodName":"reflect","descriptor":"(Ljava/lang/Object;)Ljava/lang/String;","bci":78,"role":"WINDOW_CLOSE_BEFORE"}]"#;
        let file_json = "{\n  \"breakpoints\": [\n    {\"className\": \"seed.bad.JsonLike\", \"methodName\": \"reflect\", \"descriptor\": \"(Ljava/lang/Object;)Ljava/lang/String;\", \"bci\": 78, \"role\": \"WINDOW_CLOSE_BEFORE\", \"line\": 11, \"fieldRef\": null}\n  ],\n  \"causalSharedReads\": [],\n  \"causalMutators\": []\n}";
        let path = std::env::temp_dir().join(format!(
            "rewindjvm-target-bci-{}.json",
            std::process::id()
        ));
        std::fs::write(&path, file_json).unwrap();
        let specs = [
            path.to_str().unwrap().to_string(),
            file_json.to_string(),
            WIRE.to_string(),
            "seed.bad.JsonLike#reflect:(Ljava/lang/Object;)Ljava/lang/String;@78:WINDOW_CLOSE_BEFORE"
                .to_string(),
        ];
        for spec in &specs {
            let wire = canonical_target_bci_set(Some(spec)).unwrap().unwrap();
            assert_eq!(wire, WIRE, "spec: {spec}");
            let mut args = Vec::new();
            append_wave2b_jvm_args(&mut args, &JvmCliExtra::default(), Some(&wire), Some(17));
            assert_eq!(args, vec![format!("-Drewind.targetBciSet={WIRE}")]);
        }
        let _ = std::fs::remove_file(&path);

        assert_eq!(canonical_target_bci_set(None).unwrap(), None);
        // Invalid specs are CLI errors before any JVM starts.
        assert!(canonical_target_bci_set(Some("Foo#bar:10,20")).is_err());
        assert!(canonical_target_bci_set(Some("/no/such/target-bci.json")).is_err());
        assert!(canonical_target_bci_set(Some(r#"{"breakpoints":[]}"#)).is_err());
    }

    #[test]
    fn jvm_rejects_unimplemented_perturbations_and_pinned_chaos_env() {
        use rewind_core::schema::PerturbationConfig;
        let mut p = PerturbationConfig {
            cancel_chaos: true,
            ..Default::default()
        };
        let err = check_jvm_perturbations(&mut p, false, false, &[])
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "--cancel-chaos is not implemented for the jvm runtime (implemented for: python)"
        );
        // --all-deterministic only enables what the JVM implements.
        let mut p = PerturbationConfig {
            sql_row_shuffle: true,
            detect_fs_case_mismatch: true,
            check_obstruction_freedom: true,
            ..Default::default()
        };
        check_jvm_perturbations(&mut p, false, true, &[]).unwrap();
        assert!(p.is_default());
        let mut p = PerturbationConfig {
            tz_chaos: true,
            locale_chaos: true,
            ..Default::default()
        };
        check_jvm_perturbations(&mut p, true, false, &[]).unwrap();
        assert!(p.tz_chaos && p.locale_chaos);
        let pinned = vec!["-Duser.timezone=Asia/Tokyo".to_string()];
        assert!(check_jvm_perturbations(&mut p, false, false, &pinned)
            .unwrap_err()
            .to_string()
            .contains("--tz-chaos conflicts with --jvm-arg -Duser.timezone=Asia/Tokyo"));
    }

    #[test]
    fn check_jvm_arg_accepts_hyphen_leading_values() {
        use clap::Parser;
        use rewind_cli_common::cli::RewindCli;
        let cli = RewindCli::<JvmCliExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--jvm-arg",
            "-Dseed.authorZone=UTC",
            "--jvm-arg",
            "-Xmx256m",
            "--jvm-arg=-XX:+UseSerialGC",
            "--",
            "p.T#m",
        ])
        .expect("--jvm-arg must accept values starting with '-'");
        assert_eq!(
            cli.extra.jvm_args,
            vec!["-Dseed.authorZone=UTC", "-Xmx256m", "-XX:+UseSerialGC"]
        );
    }

    #[test]
    fn merge_recorded_and_cli_jvm_args_preserves_recorded_and_overrides_same_key() {
        let recorded = vec![
            "-Xmx512m".to_string(),
            "-Dapp=old".to_string(),
            "-ea".to_string(),
            "-Drewind.gradleTask=:test".to_string(),
        ];
        let merged = merge_recorded_and_cli_jvm_args(
            &recorded,
            &["-Dapp=new".to_string(), "-Dextra=1".to_string()],
        );
        assert_eq!(
            merged,
            vec!["-Xmx512m", "-ea", "-Dapp=new", "-Dextra=1"]
        );

        let mem_replaced =
            merge_recorded_and_cli_jvm_args(&merged, &["-Xmx2g".to_string()]);
        assert_eq!(
            mem_replaced,
            vec!["-ea", "-Dapp=new", "-Dextra=1", "-Xmx2g"]
        );
    }

    #[test]
    fn resolve_for_existing_detailed_merges_cli_jvm_args_and_detects_classpath_drift() {
        use crate::agent::tests::{write_executable_java_stub, write_fake_file, TestTempDir};

        let root = TestTempDir::new("existing-detailed-drift");
        let java_exe = root.path().join("bin/java");
        write_executable_java_stub(&java_exe, "17.0.99");

        let agent_jar = root.path().join("agent.jar");
        write_fake_file(&agent_jar, b"PK\x03\x04agent");

        let classes_dir = root.path().join("classes");
        let class_file = classes_dir.join("Foo.class");
        write_fake_file(&class_file, b"v1");

        let mut record = dummy_run_record(&java_exe, &agent_jar);
        record.command = vec![
            java_exe.to_string_lossy().into_owned(),
            format!("-javaagent:{}", agent_jar.display()),
            "-Xmx512m".to_string(),
            "-Drecorded=1".to_string(),
            "-cp".to_string(),
            classes_dir.to_string_lossy().into_owned(),
            "dev.rewind.agent.RewindRunner".to_string(),
        ];
        record.inputs_hash = hash_jvm_inputs_with_config(
            &agent_jar,
            &[classes_dir.clone()],
            "17.0.99",
            &record.target,
            record.max_steps,
            record.timeout_virtual_ns,
            &[
                "-Drewind.classpathOrigin=recorded".to_string(),
                "-Xmx512m".to_string(),
                "-Drecorded=1".to_string(),
            ],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &record.perturbations,
        )
        .unwrap();

        let ctx_merged = JvmBackend {
            extra: JvmCliExtra {
                jvm_args: vec!["-Dcli=2".to_string()],
                ..Default::default()
            },
        }
        .resolve_for_existing_detailed(&record)
        .unwrap();
        let cmd = ctx_merged
            .adapter
            .build_command(&dummy_run_request(&record.target), root.path(), root.path())
            .unwrap();
        assert!(cmd.args.contains(&"-Xmx512m".to_string()), "{:?}", cmd.args);
        assert!(
            cmd.args.contains(&"-Drecorded=1".to_string()),
            "{:?}",
            cmd.args
        );
        assert!(cmd.args.contains(&"-Dcli=2".to_string()), "{:?}", cmd.args);

        write_fake_file(&class_file, b"v2");
        let ctx_drifted = JvmBackend {
            extra: JvmCliExtra::default(),
        }
        .resolve_for_existing_detailed(&record)
        .unwrap();
        let new_hash = ctx_drifted
            .inputs_hash
            .as_deref()
            .expect("recomputed inputs_hash must be Some");
        assert_ne!(new_hash, record.inputs_hash);
    }

    #[test]
    fn jvm_cli_extra_parses_gradle_arg_package_scope_and_hyphen_jvm_arg() {
        use clap::Parser;
        use rewind_cli_common::cli::{CliCommand, RewindCli};

        let cli = RewindCli::<JvmCliExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--gradle-arg=-Pfoo=1",
            "--gradle-arg",
            "-Pbar=2",
            "--include-package",
            "com.x",
            "--include-package",
            "com.y",
            "--exclude-package",
            "com.z",
            "--jvm-arg",
            "-Xmx1g",
            "--",
            "com.x.T#m",
        ])
        .unwrap();

        assert_eq!(cli.extra.gradle_args, vec!["-Pfoo=1", "-Pbar=2"]);
        assert_eq!(cli.extra.include_packages, vec!["com.x", "com.y"]);
        assert_eq!(cli.extra.exclude_packages, vec!["com.z"]);
        assert_eq!(cli.extra.jvm_args, vec!["-Xmx1g"]);
        match cli.command {
            CliCommand::Check(check_args) => {
                assert_eq!(check_args.target, vec!["com.x.T#m"]);
            }
            other => panic!("expected Check command, got {other:?}"),
        }
    }

    #[test]
    fn append_wave2b_jvm_args_forwards_and_merges_package_scope() {
        let extra = JvmCliExtra {
            include_packages: vec!["com.x".to_string(), "com.y".to_string()],
            exclude_packages: vec!["com.z".to_string()],
            ..Default::default()
        };

        let mut fresh = Vec::new();
        append_wave2b_jvm_args(&mut fresh, &extra, None, Some(21));
        assert_eq!(
            fresh,
            vec![
                "-Drewind.include=com.x,com.y",
                "-Drewind.exclude=com.z",
            ]
        );

        let extra_with_dup = JvmCliExtra {
            include_packages: vec!["com.a,com.x".to_string(), "com.y".to_string()],
            exclude_packages: vec!["com.z".to_string()],
            ..Default::default()
        };
        let mut existing = vec!["-Drewind.include=com.a".to_string()];
        append_wave2b_jvm_args(&mut existing, &extra_with_dup, None, Some(21));
        assert_eq!(
            existing,
            vec![
                "-Drewind.include=com.a,com.x,com.y",
                "-Drewind.exclude=com.z",
            ]
        );
    }

    #[test]
    fn recorded_java_executable_requires_absolute_existing_file() {
        use crate::agent::tests::{write_fake_file, TestTempDir};

        let dir = TestTempDir::new("recorded-java-exe");
        let existing = dir.path().join("bin/java");
        write_fake_file(&existing, b"java");
        let missing = dir.path().join("bin/missing-java");

        assert_eq!(
            recorded_java_executable(&[existing.to_string_lossy().into_owned()]),
            Some(existing)
        );
        assert_eq!(recorded_java_executable(&["java".to_string()]), None);
        assert_eq!(
            recorded_java_executable(&[missing.to_string_lossy().into_owned()]),
            None
        );
        assert_eq!(recorded_java_executable(&[]), None);
    }

    #[test]
    fn resolve_for_existing_detailed_recovers_recorded_java_when_ambient_java_home_is_unset() {
        use crate::agent::tests::{
            write_executable_java_stub, write_fake_file, EnvVarGuard, TestTempDir,
        };

        let env_guard = EnvVarGuard::acquire(&["JAVA_HOME"]);
        env_guard.remove("JAVA_HOME");

        let root = TestTempDir::new("existing-recover-java");
        let recorded_java = root.path().join("jdk/bin/java");
        write_executable_java_stub(&recorded_java, "21.0.5");

        let agent_jar = root.path().join("agent.jar");
        write_fake_file(&agent_jar, b"PK\x03\x04agent");

        let record = dummy_run_record(&recorded_java, &agent_jar);
        let ctx = JvmBackend {
            extra: JvmCliExtra::default(),
        }
        .resolve_for_existing_detailed(&record)
        .unwrap();
        let cmd = ctx
            .adapter
            .build_command(&dummy_run_request(&record.target), root.path(), &root.path().join("cfg.json"))
            .unwrap();
        assert_eq!(cmd.program, recorded_java.to_string_lossy());
    }

    #[test]
    fn jvm_arg_repeated_add_opens_parses_and_merges_without_dropping_pairs() {
        use clap::Parser;
        use rewind_cli_common::cli::RewindCli;

        let cli = RewindCli::<JvmCliExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--jvm-arg",
            "--add-opens",
            "--jvm-arg",
            "java.base/java.lang=ALL-UNNAMED",
            "--jvm-arg",
            "--add-opens",
            "--jvm-arg",
            "java.base/java.util=ALL-UNNAMED",
            "--",
            "p.T#m",
        ])
        .unwrap();
        assert_eq!(
            cli.extra.jvm_args,
            vec![
                "--add-opens",
                "java.base/java.lang=ALL-UNNAMED",
                "--add-opens",
                "java.base/java.util=ALL-UNNAMED",
            ]
        );

        let merged_fresh = merge_recorded_and_cli_jvm_args(&[], &cli.extra.jvm_args);
        assert_eq!(merged_fresh, cli.extra.jvm_args);

        let recorded = vec![
            "--add-opens".to_string(),
            "java.base/java.lang=ALL-UNNAMED".to_string(),
            "-Xmx512m".to_string(),
        ];
        let cli_with_dup = vec![
            "--add-opens".to_string(),
            "java.base/java.lang=ALL-UNNAMED".to_string(),
            "--add-opens".to_string(),
            "java.base/java.util=ALL-UNNAMED".to_string(),
        ];
        let merged = merge_recorded_and_cli_jvm_args(&recorded, &cli_with_dup);
        assert_eq!(
            merged,
            vec![
                "--add-opens",
                "java.base/java.lang=ALL-UNNAMED",
                "-Xmx512m",
                "--add-opens",
                "java.base/java.util=ALL-UNNAMED",
            ]
        );
    }

    #[test]
    fn resolve_for_existing_under_shuffle_classpath_does_not_double_shuffle_on_replay() {
        use crate::agent::tests::{write_executable_java_stub, write_fake_file, TestTempDir};
        use clap::Parser;
        use rewind_cli_common::cli::{CliCommand, ReplayArgs, RewindCli};
        use rewind_cli_common::commands::execute_replay_with_backend;
        use rewind_core::runner::RunRequest;
        use rewind_core::schema::RunStatus;
        use rewind_core::store::RunStore;
        use std::path::Path;

        let root = TestTempDir::new("shuffle-cp-replay");
        let java_exe = root.path().join("jdk/bin/java");
        write_executable_java_stub(&java_exe, "21.0.5");
        let agent_jar = root.path().join("agent.jar");
        write_fake_file(&agent_jar, b"PK\x03\x04agent");

        let mut cp_entries = Vec::new();
        for name in ["a.jar", "b.jar", "c.jar", "d.jar"] {
            let p = root.path().join(name);
            write_fake_file(&p, name.as_bytes());
            cp_entries.push(p);
        }
        cp_entries.push(agent_jar.clone());
        let orig_cp = std::env::join_paths(&cp_entries)
            .unwrap()
            .to_string_lossy()
            .into_owned();

        let argv = vec![
            "rewindjvm",
            "check",
            "--cp",
            &orig_cp,
            "--agent-jar",
            agent_jar.to_str().unwrap(),
            "--shuffle-classpath",
            "--seed",
            "42",
            "com.example.Test#m",
        ];
        let cli = RewindCli::<JvmCliExtra>::try_parse_from(argv).unwrap();
        let CliCommand::Check(check_args) = cli.command else {
            unreachable!();
        };
        let backend = JvmBackend { extra: cli.extra };
        let resolved = backend.resolve_for_check(&check_args, 1_000_000).unwrap();

        let mut req = dummy_run_request("com.example.Test#m");
        req.seed = 42;
        req.perturbations.shuffle_classpath = true;

        // First launch: shuffles orig_cp once for seed 42.
        let first_cmd = resolved
            .adapter
            .build_command(&req, root.path(), &root.path().join(".worker_config.json"))
            .unwrap();
        let first_cp_idx = first_cmd.args.iter().position(|a| a == "-cp").unwrap() + 1;
        let first_cp = first_cmd.args[first_cp_idx].clone();
        assert_ne!(first_cp, orig_cp);

        // Simulate recorded command from first run, recover via resolve_for_existing_detailed,
        // and verify replay command emits the EXACT same 1x shuffled CP (never double-shuffled)
        // while clean baseline (--shuffle-classpath=false) recovers the exact unshuffled orig_cp.
        let mut rec = dummy_run_record(&java_exe, &agent_jar);
        rec.seed = 42;
        rec.perturbations.shuffle_classpath = true;
        rec.command = std::iter::once(first_cmd.program.clone())
            .chain(first_cmd.args.clone())
            .collect();

        let plain_backend = JvmBackend {
            extra: JvmCliExtra::default(),
        };
        let existing = plain_backend.resolve_for_existing_detailed(&rec).unwrap();
        let replay_cmd = existing
            .adapter
            .build_command(&req, root.path(), &root.path().join(".worker_config.json"))
            .unwrap();
        let replay_cp_idx = replay_cmd.args.iter().position(|a| a == "-cp").unwrap() + 1;
        assert_eq!(
            replay_cmd.args[replay_cp_idx], first_cp,
            "JVM replay under --shuffle-classpath must keep exact first-run shuffled classpath without double-shuffling"
        );

        let mut clean_req = req.clone();
        clean_req.perturbations.shuffle_classpath = false;
        let clean_cmd = existing
            .adapter
            .build_command(&clean_req, root.path(), &root.path().join(".worker_config.json"))
            .unwrap();
        let clean_cp_idx = clean_cmd.args.iter().position(|a| a == "-cp").unwrap() + 1;
        assert_eq!(clean_cmd.args[clean_cp_idx], orig_cp);

        // Also test fallback recorded CP when a gradleTask is present in record.command.
        let mut gradle_fallback_rec = rec.clone();
        gradle_fallback_rec
            .command
            .insert(2, "-Drewind.gradleTask=:missing:test".to_string());
        let existing_fallback = plain_backend
            .resolve_for_existing_detailed(&gradle_fallback_rec)
            .unwrap();
        let fallback_replay_cmd = existing_fallback
            .adapter
            .build_command(&req, root.path(), &root.path().join(".worker_config.json"))
            .unwrap();
        let fb_cp_idx = fallback_replay_cmd.args.iter().position(|a| a == "-cp").unwrap() + 1;
        assert_eq!(fallback_replay_cmd.args[fb_cp_idx], first_cp);

        // Exercise execute_replay_with_backend end-to-end with a wrapper backend returning existing.
        let store = RunStore::new(root.path().join("runs"));
        let parent_dir = store.root().join("parent_shuf");
        std::fs::create_dir_all(&parent_dir).unwrap();
        let ev_bytes = b"{\"step\":0,\"t\":0,\"tid\":\"T0\",\"kind\":\"RUN_START\",\"op\":\"start\",\"loc\":\"\",\"res\":\"\",\"detail\":\"ok\"}\n";
        std::fs::write(parent_dir.join("events.jsonl"), ev_bytes).unwrap();
        rewind_core::schedule::Schedule::new(42, Vec::new())
            .write_to_file(&parent_dir.join("schedule.bin"))
            .unwrap();
        rec.run_id = "parent_shuf".to_string();
        rec.status = RunStatus::Pass;
        rec.steps = 0;
        rec.event_count = 1;
        rec.event_hash = rewind_core::events::compute_event_hash(ev_bytes);
        store.write_run_record(&parent_dir, &rec).unwrap();

        struct CaptureCpAdapter {
            inner: JvmWorker,
        }
        impl WorkerAdapter for CaptureCpAdapter {
            fn build_command(
                &self,
                req: &RunRequest,
                run_dir: &Path,
                config_path: &Path,
            ) -> anyhow::Result<rewind_core::runner::WorkerCommand> {
                let inner_cmd = self.inner.build_command(req, run_dir, config_path)?;
                let cp_idx = inner_cmd.args.iter().position(|a| a == "-cp").unwrap() + 1;
                let seen_cp = inner_cmd.args[cp_idx].clone();
                let script = r#"
import json, os, sys
seen_cp = sys.argv[1]
with open(os.environ["REWIND_CONFIG"]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
with open(os.path.join(run_dir, "seen_cp.txt"), "w") as f:
    f.write(seen_cp)
with open(os.path.join(run_dir, "events.jsonl"), "w") as f:
    f.write('{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}\n')
data = bytearray(b"RWND") + (1).to_bytes(2, "little") + (0).to_bytes(2, "little") + int(cfg["seed"]).to_bytes(8, "little") + bytes([0, 0])
with open(os.path.join(run_dir, "schedule.bin"), "wb") as f:
    f.write(data)
with open(os.path.join(run_dir, ".worker_result.json"), "w") as f:
    json.dump({"status":"pass","exitCode":0,"steps":0,"virtualTimeNs":0,"failure":None}, f)
"#;
                Ok(rewind_core::runner::WorkerCommand {
                    program: "python3".to_string(),
                    args: vec!["-c".to_string(), script.to_string(), seen_cp],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }
        struct CaptureBackend {
            orig_cp: String,
            first_cp: String,
            agent_jar: PathBuf,
            java_exe: PathBuf,
            work_dir: PathBuf,
        }
        impl rewind_cli_common::commands::CliBackend for CaptureBackend {
            fn tool_name(&self) -> &'static str {
                "rewindjvm"
            }
            fn resolve_for_check(
                &self,
                _: &rewind_cli_common::cli::CheckArgs,
                _: u64,
            ) -> anyhow::Result<rewind_cli_common::commands::ResolvedRunContext> {
                unreachable!()
            }
            fn resolve_for_existing(
                &self,
                record: &RunRecord,
            ) -> anyhow::Result<(Box<dyn WorkerAdapter>, String, String)> {
                let unshuffled = if record.perturbations.shuffle_classpath {
                    worker::unshuffle_classpath_for_seed(&self.first_cp, &self.agent_jar, record.seed)
                } else {
                    self.orig_cp.clone()
                };
                assert_eq!(unshuffled, self.orig_cp);
                Ok((
                    Box::new(CaptureCpAdapter {
                        inner: JvmWorker {
                            java_exe: self.java_exe.clone(),
                            agent_jar: self.agent_jar.clone(),
                            classpath: unshuffled,
                            jvm_args: Vec::new(),
                            environment: Vec::new(),
                            junit_mode: false,
                            work_dir: self.work_dir.clone(),
                            classpath_already_shuffled: false,
                        },
                    }),
                    "method".to_string(),
                    "line".to_string(),
                ))
            }
        }

        let replay_args = ReplayArgs {
            run_id: "parent_shuf".to_string(),
            store: Some(store.root().to_path_buf()),
            debug: false,
            max_steps: None,
            timeout_virtual: None,
            wall_timeout: None,
            granularity: None,
            json: false,
        };
        let replay_out = execute_replay_with_backend(
            &replay_args,
            &CaptureBackend {
                orig_cp,
                first_cp: first_cp.clone(),
                agent_jar,
                java_exe,
                work_dir: root.path().to_path_buf(),
            },
            &store,
            &rec,
            parent_dir,
        )
        .unwrap();
        let (_, child_dir) = store.resolve_run(&replay_out.run.run_id).unwrap();
        let seen_cp = std::fs::read_to_string(child_dir.join("seen_cp.txt")).unwrap();
        assert_eq!(seen_cp, first_cp);
        assert!(replay_out.run.perturbations.shuffle_classpath);
    }

    #[test]
    fn resolve_for_check_and_existing_preserve_pinned_jvm_tz_and_locale_without_false_drift() {
        use crate::agent::tests::{write_executable_java_stub, write_fake_file, TestTempDir};
        use clap::Parser;
        use rewind_cli_common::cli::{CliCommand, RewindCli};
        use rewind_core::runner::RunMode;
        use rewind_core::schema::RunStatus;

        let root = TestTempDir::new("pinned-jvm-tz-locale");
        let java_exe = root.path().join("jdk/bin/java");
        write_executable_java_stub(&java_exe, "21.0.5");
        let agent_jar = root.path().join("agent.jar");
        write_fake_file(&agent_jar, b"PK\x03\x04agent");
        let cp = root.path().join("classes");
        write_fake_file(&cp.join("Example.class"), b"\xCA\xFE\xBA\xBE");
        let cp_str = std::env::join_paths([cp.as_path(), agent_jar.as_path()])
            .unwrap()
            .to_string_lossy()
            .into_owned();

        let cli = RewindCli::<JvmCliExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--cp",
            &cp_str,
            "--agent-jar",
            agent_jar.to_str().unwrap(),
            "--jvm-arg",
            "-Duser.timezone=Europe/Berlin",
            "--jvm-arg",
            "-Duser.language=tr",
            "--jvm-arg",
            "-Duser.country=TR",
            "--",
            "Example#test",
        ])
        .unwrap();
        let CliCommand::Check(check_args) = cli.command else {
            unreachable!();
        };
        let extra = cli.extra;
        // Inject java_exe into dummy_run_record later; here use PATH or JAVA_HOME-independent check
        // via dummy record built from first_cmd after pointing sample worker or PATH isn't needed if JAVA_HOME is set?
        // Instead override PATH/JAVA_HOME? Avoid env races: test `resolve_for_check` only if java is on PATH/JAVA_HOME;
        // if system java is absent, we still test `dummy_run_request` + `resolve_for_existing_detailed`.
        if let Ok(resolved) = (JvmBackend { extra: extra.clone() }).resolve_for_check(&check_args, 1_000_000) {
            assert_eq!(resolved.timezone, "Europe/Berlin");
            assert_eq!(resolved.locale, "tr_TR");

            let mut req = dummy_run_request("Example#test");
            req.timezone = resolved.timezone.clone();
            req.locale = resolved.locale.clone();
            let first_cmd = resolved
                .adapter
                .build_command(&req, root.path(), &root.path().join(".worker_config.json"))
                .unwrap();
            assert!(first_cmd.args.contains(&"-Duser.timezone=Europe/Berlin".to_string()));
            assert!(first_cmd.args.contains(&"-Duser.language=tr".to_string()));
            assert!(first_cmd.args.contains(&"-Duser.country=TR".to_string()));
            assert!(first_cmd
                .env
                .iter()
                .any(|(k, v)| k == "TZ" && v == "Europe/Berlin"));

            let mut rec = dummy_run_record(&java_exe, &agent_jar);
            rec.runtime_version = resolved.runtime_version.clone();
            rec.target = resolved.target.clone();
            rec.max_steps = check_args.max_steps;
            rec.timeout_virtual_ns = 1_000_000;
            rec.timezone = resolved.timezone.clone();
            rec.locale = resolved.locale.clone();
            rec.inputs_hash = resolved.inputs_hash.clone();
            rec.command = std::iter::once(first_cmd.program.clone())
                .chain(first_cmd.args.clone())
                .collect();

            let plain = JvmBackend {
                extra: JvmCliExtra::default(),
            };
            let existing = plain.resolve_for_existing_detailed(&rec).unwrap();
            assert_eq!(
                existing.inputs_hash.as_deref(),
                Some(rec.inputs_hash.as_str()),
                "replaying pinned JVM tz/locale must not report false inputsDrift"
            );
            // Replay command even with default RunRequest timezone/locale keeps pinned flags + TZ!
            let mut plain_req = dummy_run_request("Example#test");
            plain_req.mode = RunMode::Replay {
                parent_run_id: rec.run_id.clone(),
                parent_dir: root.path().to_path_buf(),
            };
            let replay_cmd = existing
                .adapter
                .build_command(&plain_req, root.path(), &root.path().join(".worker_config.json"))
                .unwrap();
            assert!(replay_cmd.args.contains(&"-Duser.timezone=Europe/Berlin".to_string()));
            assert!(replay_cmd.args.contains(&"-Duser.language=tr".to_string()));
            assert!(replay_cmd.args.contains(&"-Duser.country=TR".to_string()));
            assert!(replay_cmd
                .env
                .iter()
                .any(|(k, v)| k == "TZ" && v == "Europe/Berlin"));
        }

        // Also explicitly verify explicit `-Duser.timezone=UTC` pinned after `-Drewind.classpathOrigin=cp`
        // survives DST RunRecord during replay.
        let _ = extra.jvm_args.len();
        let mut pinned_utc_rec = dummy_run_record(&java_exe, &agent_jar);
        pinned_utc_rec.timezone = rewind_core::prng::perturbation_caps::DST_TIMEZONE.to_string();
        pinned_utc_rec.perturbations.clock_epoch = Some(rewind_core::schema::ClockEpoch::Dst);
        pinned_utc_rec.status = RunStatus::Fail;
        pinned_utc_rec.command = vec![
            java_exe.to_string_lossy().into_owned(),
            format!("-javaagent:{}", agent_jar.display()),
            "-Drewind.classpathOrigin=cp".to_string(),
            "-Duser.timezone=UTC".to_string(),
            "-Duser.language=en".to_string(),
            "-Duser.country=US".to_string(),
            "-cp".to_string(),
            cp_str,
            "dev.rewind.agent.RewindRunner".to_string(),
        ];
        let existing_utc = (JvmBackend {
            extra: JvmCliExtra::default(),
        })
        .resolve_for_existing_detailed(&pinned_utc_rec)
        .unwrap();
        let mut dst_req = dummy_run_request(&pinned_utc_rec.target);
        dst_req.timezone = rewind_core::prng::perturbation_caps::DST_TIMEZONE.to_string();
        dst_req.perturbations.clock_epoch = Some(rewind_core::schema::ClockEpoch::Dst);
        let replay_utc_cmd = existing_utc
            .adapter
            .build_command(&dst_req, root.path(), &root.path().join(".worker_config.json"))
            .unwrap();
        assert!(replay_utc_cmd.args.contains(&"-Duser.timezone=UTC".to_string()));
        assert!(replay_utc_cmd.args.contains(&"-Duser.language=en".to_string()));
        assert!(replay_utc_cmd.args.contains(&"-Duser.country=US".to_string()));
        assert!(replay_utc_cmd.env.iter().any(|(k, v)| k == "TZ" && v == "UTC"));
    }

    #[test]
    fn parse_recorded_command_recovers_durable_cp_and_ignores_missing_rewind_argfile() {
        let root = crate::agent::tests::TestTempDir::new("recorded-cp-argfile");
        let long_entries: Vec<PathBuf> = (0..35)
            .map(|i| root.path().join(format!("dep-{i}.jar")))
            .collect();
        let long_cp = std::env::join_paths(&long_entries)
            .unwrap()
            .to_string_lossy()
            .into_owned();

        let expanded = rewind_core::runner::expand_rewind_argfiles_in_command(&[
            "java".to_string(),
            "-javaagent:/opt/agent.jar".to_string(),
            worker::classpath_args(&long_cp, root.path()).unwrap()[0].clone(),
            "dev.rewind.agent.RewindRunner".to_string(),
        ]);
        assert_eq!(
            expanded,
            vec![
                "java".to_string(),
                "-javaagent:/opt/agent.jar".to_string(),
                "-cp".to_string(),
                long_cp.clone(),
                "dev.rewind.agent.RewindRunner".to_string(),
            ]
        );
        let parsed = parse_recorded_command(&expanded);
        assert_eq!(parsed.classpath.as_deref(), Some(long_cp.as_str()));

        // Missing legacy `@rewind-*.args` file must not leak into `jvm_args` as a bogus flag.
        let missing_arg = format!("@{}", root.path().join("rewind-999-0-dead.args").display());
        let parsed_stale = parse_recorded_command(&[
            "java".to_string(),
            missing_arg.clone(),
            "dev.rewind.agent.RewindRunner".to_string(),
        ]);
        assert!(parsed_stale.classpath.is_none());
        assert!(!parsed_stale.jvm_args.contains(&missing_arg));
    }

    #[test]
    fn gradle_probed_check_followed_by_resolve_for_existing_has_zero_inputs_drift() {
        use crate::agent::tests::{
            write_executable_java_stub, write_fake_file, EnvVarGuard, TestTempDir,
        };
        use clap::Parser;
        use rewind_cli_common::cli::{CliCommand, RewindCli};
        use rewind_cli_common::commands::detect_inputs_drift;
        use rewind_core::prng::perturbation_caps::DST_TIMEZONE;
        use rewind_core::runner::RunMode;
        use rewind_core::schema::ClockEpoch;

        // First verify direct filtering contract on worker-synthesized vs user JVM args.
        let sample_args = vec![
            "-Dfile.encoding=UTF-8".to_string(),
            "-Duser.country=US".to_string(),
            "-Duser.language=en".to_string(),
            "-Duser.variant=".to_string(),
            "-ea".to_string(),
            "-Drewind.gradleTask=:core:test".to_string(),
            "-Drewind.classpathOrigin=gradle-probe".to_string(),
            "-Drewind.granularity=full".to_string(),
            "-XX:TieredStopAtLevel=1".to_string(),
            "-XX:+TieredCompilation".to_string(),
            "-XX:+UseSerialGC".to_string(),
            "-XX:-UsePerfData".to_string(),
            "-Duser.timezone=UTC".to_string(),
            "-Xmx768m".to_string(),
        ];
        assert_eq!(
            jvm_args_for_inputs_hash(&sample_args),
            vec![
                "-Drewind.gradleTask=:core:test".to_string(),
                "-Xmx768m".to_string(),
            ]
        );

        let _env = EnvVarGuard::acquire(&["JAVA_HOME", "REWIND_SKIP_GRADLE_PROBE"]);
        let root = TestTempDir::new("oss02-gradle-probe-no-drift");
        let jdk_dir = root.path().join("jdk");
        let java_exe = jdk_dir.join("bin/java");
        write_executable_java_stub(&java_exe, "21.0.5");
        _env.set("JAVA_HOME", &jdk_dir);
        _env.set("REWIND_SKIP_GRADLE_PROBE", std::path::Path::new("1"));

        let agent_jar = root.path().join("agent.jar");
        write_fake_file(&agent_jar, b"PK\x03\x04agent");
        let lib_dir = root.path().join("lib");
        write_fake_file(&lib_dir.join("dep.jar"), b"PK\x03\x04dep");
        let classes = root.path().join("classes");
        write_fake_file(&classes.join("Example.class"), b"\xCA\xFE\xBA\xBE");
        let cp_str = format!(
            "{}{}{}",
            classes.display(),
            if cfg!(windows) { ";" } else { ":" },
            lib_dir.join("*").display()
        );

        let cli = RewindCli::<JvmCliExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--cp",
            &cp_str,
            "--agent-jar",
            agent_jar.to_str().unwrap(),
            "--jvm-arg",
            "-Dfile.encoding=UTF-8",
            "--jvm-arg",
            "-Duser.country=US",
            "--jvm-arg",
            "-Duser.language=en",
            "--jvm-arg",
            "-Duser.variant=",
            "--jvm-arg",
            "-ea",
            "--jvm-arg",
            "-Drewind.gradleTask=:core:test",
            "--",
            "Example#test",
        ])
        .unwrap();
        let CliCommand::Check(check_args) = cli.command else {
            unreachable!();
        };
        let resolved = (JvmBackend { extra: cli.extra })
            .resolve_for_check(&check_args, 1_000_000)
            .unwrap();

        let mut req = dummy_run_request("Example#test");
        req.mode = RunMode::Check;
        req.timezone = resolved.timezone.clone();
        req.locale = resolved.locale.clone();
        let worker_cmd = resolved
            .adapter
            .build_command(&req, root.path(), &root.path().join(".worker_config.json"))
            .unwrap();

        let mut rec = dummy_run_record(&java_exe, &agent_jar);
        rec.runtime_version = resolved.runtime_version.clone();
        rec.target = resolved.target.clone();
        rec.max_steps = check_args.max_steps;
        rec.timeout_virtual_ns = 1_000_000;
        rec.timezone = resolved.timezone.clone();
        rec.locale = resolved.locale.clone();
        rec.inputs_hash = resolved.inputs_hash.clone();
        // Simulate Gradle-probe-originated recorded command (including worker-synthesized flags).
        rec.command = std::iter::once(worker_cmd.program.clone())
            .chain(worker_cmd.args.iter().map(|a| {
                if a.starts_with("-Drewind.classpathOrigin=") {
                    "-Drewind.classpathOrigin=gradle-probe".to_string()
                } else {
                    a.clone()
                }
            }))
            .collect();

        let plain = JvmBackend {
            extra: JvmCliExtra::default(),
        };
        let existing = plain.resolve_for_existing_detailed(&rec).unwrap();
        assert_eq!(
            existing.inputs_hash.as_deref(),
            Some(rec.inputs_hash.as_str()),
            "immediate replay/prove after check must not report spurious inputsDrift"
        );
        assert!(detect_inputs_drift(&rec.inputs_hash, existing.inputs_hash.as_deref().unwrap()).is_none());

        // Also check under non-default DST timezone (worker emits `-Duser.timezone=America/New_York` before origin).
        let dst_cli = RewindCli::<JvmCliExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--clock-epoch",
            "dst",
            "--cp",
            &cp_str,
            "--agent-jar",
            agent_jar.to_str().unwrap(),
            "--jvm-arg",
            "-Dfile.encoding=UTF-8",
            "--jvm-arg",
            "-Duser.country=US",
            "--jvm-arg",
            "-Duser.language=en",
            "--jvm-arg",
            "-Duser.variant=",
            "--jvm-arg",
            "-ea",
            "--jvm-arg",
            "-Drewind.gradleTask=:core:test",
            "--",
            "Example#test",
        ])
        .unwrap();
        let CliCommand::Check(dst_check_args) = dst_cli.command else {
            unreachable!();
        };
        let dst_resolved = (JvmBackend { extra: dst_cli.extra })
            .resolve_for_check(&dst_check_args, 1_000_000)
            .unwrap();
        let mut dst_req = dummy_run_request("Example#test");
        dst_req.mode = RunMode::Check;
        dst_req.timezone = rewind_cli_common::cli::effective_timezone_for_clock_epoch(
            &dst_resolved.timezone,
            dst_resolved.perturbations.clock_epoch,
        );
        dst_req.locale = dst_resolved.locale.clone();
        dst_req.perturbations = dst_resolved.perturbations.clone();
        let dst_cmd = dst_resolved
            .adapter
            .build_command(&dst_req, root.path(), &root.path().join(".worker_config.json"))
            .unwrap();
        let mut dst_rec = dummy_run_record(&java_exe, &agent_jar);
        dst_rec.runtime_version = dst_resolved.runtime_version.clone();
        dst_rec.target = dst_resolved.target.clone();
        dst_rec.max_steps = dst_check_args.max_steps;
        dst_rec.timeout_virtual_ns = 1_000_000;
        dst_rec.timezone = dst_req.timezone.clone();
        dst_rec.locale = dst_resolved.locale.clone();
        dst_rec.perturbations = dst_resolved.perturbations.clone();
        dst_rec.inputs_hash = dst_resolved.inputs_hash.clone();
        dst_rec.command = std::iter::once(dst_cmd.program)
            .chain(dst_cmd.args.into_iter().map(|a| {
                if a.starts_with("-Drewind.classpathOrigin=") {
                    "-Drewind.classpathOrigin=gradle-probe".to_string()
                } else {
                    a
                }
            }))
            .collect();
        let existing_dst = plain.resolve_for_existing_detailed(&dst_rec).unwrap();
        assert_eq!(
            existing_dst.inputs_hash.as_deref(),
            Some(dst_rec.inputs_hash.as_str())
        );
        let _ = (DST_TIMEZONE, ClockEpoch::Dst);

        // Live Gradle-probe check -> worker command -> live Gradle-probe resolve_for_existing_detailed_in
        // (both check and replay succeed via `./gradlew`, zero `inputsDrift`).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let g_root = TestTempDir::new("oss02-live-gradlew");
            let g_canon = std::fs::canonicalize(g_root.path()).unwrap();
            let g_classes = g_canon.join("build/classes/java/test");
            let g_dep = g_canon.join("libs/dep.jar");
            write_fake_file(&g_classes.join("ExampleTest.class"), b"\xCA\xFE\xBA\xBE");
            write_fake_file(&g_dep, b"PK\x03\x04dep");
            let g_agent = g_canon.join("agent.jar");
            write_fake_file(&g_agent, b"PK\x03\x04agent");
            let gradlew = g_canon.join("gradlew");
            let probe_log = g_canon.join("probe_calls.log");
            std::fs::write(
                &gradlew,
                format!(
                    "#!/bin/sh\n\
                     printf 'call:%s\\n' \"$*\" >> {log}\n\
                     echo 'REWIND_TEST_TASK_PATH=:core:test'\n\
                     echo 'REWIND_TEST_PROJECT_DIR={r}'\n\
                     echo 'REWIND_TEST_CLASSES_DIRS={cls}'\n\
                     echo 'REWIND_TEST_CLASSPATH={cls}:{dep}'\n\
                     echo 'REWIND_TEST_JVM_ARGS_JSON=[\"-ea\",\"-Xmx512m\"]'\n\
                     echo 'REWIND_TEST_SYSPROPS_JSON={{\"file.encoding\":\"UTF-8\",\"user.country\":\"US\",\"user.language\":\"en\",\"user.variant\":\"\"}}'\n",
                    log = probe_log.display(),
                    r = g_canon.display(),
                    cls = g_classes.display(),
                    dep = g_dep.display(),
                ),
            )
            .unwrap();
            std::fs::set_permissions(&gradlew, std::fs::Permissions::from_mode(0o755)).unwrap();

            let g_cli = RewindCli::<JvmCliExtra>::try_parse_from([
                "rewindjvm",
                "check",
                "--no-cache",
                "--agent-jar",
                g_agent.to_str().unwrap(),
                "--",
                "ExampleTest#m",
            ])
            .unwrap();
            let CliCommand::Check(g_check) = g_cli.command else {
                unreachable!();
            };
            let g_resolved = (JvmBackend { extra: g_cli.extra })
                .resolve_for_check_in(&g_check, 1_000_000, &g_canon)
                .unwrap();
            let mut g_req = dummy_run_request("ExampleTest#m");
            g_req.mode = RunMode::Check;
            g_req.timezone = g_resolved.timezone.clone();
            g_req.locale = g_resolved.locale.clone();
            let g_cmd = g_resolved
                .adapter
                .build_command(&g_req, &g_canon, &g_canon.join(".worker_config.json"))
                .unwrap();
            assert!(
                g_cmd
                    .args
                    .contains(&"-Drewind.classpathOrigin=gradle-probe".to_string()),
                "{:?}",
                g_cmd.args
            );
            let mut g_rec = dummy_run_record(&java_exe, &g_agent);
            g_rec.runtime_version = g_resolved.runtime_version.clone();
            g_rec.target = g_resolved.target.clone();
            g_rec.max_steps = g_check.max_steps;
            g_rec.timeout_virtual_ns = 1_000_000;
            g_rec.timezone = g_resolved.timezone.clone();
            g_rec.locale = g_resolved.locale.clone();
            g_rec.inputs_hash = g_resolved.inputs_hash.clone();
            g_rec.command = std::iter::once(g_cmd.program)
                .chain(g_cmd.args)
                .collect();

            let g_existing = plain
                .resolve_for_existing_detailed_in(&g_rec, &g_canon)
                .unwrap();
            assert_eq!(
                g_existing.inputs_hash.as_deref(),
                Some(g_rec.inputs_hash.as_str()),
                "live Gradle-probed replay must produce zero inputsDrift"
            );
            assert!(
                detect_inputs_drift(&g_rec.inputs_hash, g_existing.inputs_hash.as_deref().unwrap())
                    .is_none()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn o_rust_08_hashes_and_launches_relative_classpath_against_effective_gradle_work_dir() {
        use crate::agent::tests::{
            write_executable_java_stub, write_fake_file, EnvVarGuard, TestTempDir,
        };
        use clap::Parser;
        use rewind_cli_common::cli::{CliCommand, RewindCli};
        use rewind_cli_common::commands::detect_inputs_drift;
        use rewind_core::runner::RunMode;
        use std::os::unix::fs::PermissionsExt;

        let _env = EnvVarGuard::acquire(&["JAVA_HOME", "REWIND_SKIP_GRADLE_PROBE"]);
        _env.remove("REWIND_SKIP_GRADLE_PROBE");

        let root = TestTempDir::new("o-rust-08-gradle-wd");
        let root_canon = std::fs::canonicalize(root.path()).unwrap();
        let sub_dir = root_canon.join("subproject");
        let jdk_dir = root_canon.join("jdk");
        let java_exe = jdk_dir.join("bin/java");
        write_executable_java_stub(&java_exe, "21.0.5");
        _env.set("JAVA_HOME", &jdk_dir);

        let agent_jar = root_canon.join("agent.jar");
        write_fake_file(&agent_jar, b"PK\x03\x04agent");

        // Decoy relative jar at CLI CWD (`root_canon/libs/rel.jar`) vs real jar in Gradle working_dir (`sub_dir/libs/rel.jar`).
        let cwd_decoy_jar = root_canon.join("libs/rel.jar");
        let sub_real_jar = sub_dir.join("libs/rel.jar");
        write_fake_file(&cwd_decoy_jar, b"decoy-v1");
        write_fake_file(&sub_real_jar, b"real-v1");
        write_fake_file(
            &sub_dir.join("build/classes/java/test/SubTest.class"),
            b"\xCA\xFE\xBA\xBE",
        );

        let gradlew = root_canon.join("gradlew");
        std::fs::write(
            &gradlew,
            format!(
                "#!/bin/sh\n\
                 echo 'REWIND_TEST_TASK_PATH=:subproject:test'\n\
                 echo 'REWIND_TEST_PROJECT_DIR={sub}'\n\
                 echo 'REWIND_TEST_WORKING_DIR={sub}'\n\
                 echo 'REWIND_TEST_CLASSES_DIRS=build/classes/java/test'\n\
                 echo 'REWIND_TEST_CLASSPATH=libs/rel.jar:build/classes/java/test'\n\
                 echo 'REWIND_TEST_JVM_ARGS_JSON=[]'\n\
                 echo 'REWIND_TEST_SYSPROPS_JSON={{}}'\n",
                sub = sub_dir.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&gradlew, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cli = RewindCli::<JvmCliExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--no-cache",
            "--agent-jar",
            agent_jar.to_str().unwrap(),
            "--gradle-task",
            ":subproject:test",
            "--",
            "SubTest#m",
        ])
        .unwrap();
        let CliCommand::Check(check_args) = cli.command else {
            unreachable!();
        };
        let resolved1 = (JvmBackend { extra: cli.extra })
            .resolve_for_check_in(&check_args, 1_000_000, &root_canon)
            .unwrap();

        let mut req = dummy_run_request("SubTest#m");
        req.mode = RunMode::Check;
        let cmd = resolved1
            .adapter
            .build_command(&req, &root_canon, &root_canon.join(".worker_config.json"))
            .unwrap();
        assert_eq!(cmd.cwd.as_deref(), Some(sub_dir.as_path()));
        let cp_val = &cmd.args[cmd.args.iter().position(|a| a == "-cp").unwrap() + 1];
        let cp_entries: Vec<std::path::PathBuf> = std::env::split_paths(cp_val).collect();
        assert!(cp_entries.iter().all(|p| p.is_absolute()), "{cp_entries:?}");
        assert!(cp_entries.contains(&sub_real_jar), "{cp_entries:?}");

        // Mutating the decoy jar under CLI CWD must NOT change inputs_hash.
        write_fake_file(&cwd_decoy_jar, b"decoy-v2");
        let mut rec = dummy_run_record(&java_exe, &agent_jar);
        rec.runtime_version = resolved1.runtime_version.clone();
        rec.target = resolved1.target.clone();
        rec.max_steps = check_args.max_steps;
        rec.timeout_virtual_ns = 1_000_000;
        rec.timezone = resolved1.timezone.clone();
        rec.locale = resolved1.locale.clone();
        rec.inputs_hash = resolved1.inputs_hash.clone();
        rec.command = std::iter::once(cmd.program.clone())
            .chain(cmd.args.clone())
            .collect();

        let plain = JvmBackend {
            extra: JvmCliExtra::default(),
        };
        let unchanged = plain
            .resolve_for_existing_detailed_in(&rec, &root_canon)
            .unwrap();
        assert_eq!(
            unchanged.inputs_hash.as_deref(),
            Some(resolved1.inputs_hash.as_str())
        );

        // Mutating the real jar in Gradle's working_dir MUST invalidate inputs_hash.
        write_fake_file(&sub_real_jar, b"real-v2");
        let mutated = plain
            .resolve_for_existing_detailed_in(&rec, &root_canon)
            .unwrap();
        assert_ne!(
            mutated.inputs_hash.as_deref(),
            Some(resolved1.inputs_hash.as_str())
        );
        assert!(
            detect_inputs_drift(&resolved1.inputs_hash, mutated.inputs_hash.as_deref().unwrap())
                .is_some()
        );
    }

    #[cfg(unix)]
    #[test]
    fn s_rust_02_hashes_and_launches_relative_extra_javaagent_against_work_dir() {
        use crate::agent::tests::{
            write_executable_java_stub, write_fake_file, EnvVarGuard, TestTempDir,
        };
        use clap::Parser;
        use rewind_cli_common::cli::{CliCommand, RewindCli};
        use rewind_cli_common::commands::detect_inputs_drift;
        use rewind_core::runner::RunMode;
        use std::os::unix::fs::PermissionsExt;

        let _env = EnvVarGuard::acquire(&["JAVA_HOME", "REWIND_SKIP_GRADLE_PROBE"]);
        _env.remove("REWIND_SKIP_GRADLE_PROBE");

        let root = TestTempDir::new("s-rust-02-extra-javaagent");
        let root_canon = std::fs::canonicalize(root.path()).unwrap();
        let sub_dir = root_canon.join("subproject");
        let jdk_dir = root_canon.join("jdk");
        let java_exe = jdk_dir.join("bin/java");
        write_executable_java_stub(&java_exe, "21.0.5");
        _env.set("JAVA_HOME", &jdk_dir);

        let agent_jar = root_canon.join("agent.jar");
        write_fake_file(&agent_jar, b"PK\x03\x04agent");
        let decoy_extra = root_canon.join("agents/custom.jar");
        let real_extra = sub_dir.join("agents/custom.jar");
        write_fake_file(&decoy_extra, b"decoy-v1");
        write_fake_file(&real_extra, b"real-v1");
        write_fake_file(
            &sub_dir.join("build/classes/java/test/SubTest.class"),
            b"\xCA\xFE\xBA\xBE",
        );

        let gradlew = root_canon.join("gradlew");
        std::fs::write(
            &gradlew,
            format!(
                "#!/bin/sh\n\
                 echo 'REWIND_TEST_TASK_PATH=:subproject:test'\n\
                 echo 'REWIND_TEST_PROJECT_DIR={sub}'\n\
                 echo 'REWIND_TEST_WORKING_DIR={sub}'\n\
                 echo 'REWIND_TEST_CLASSES_DIRS=build/classes/java/test'\n\
                 echo 'REWIND_TEST_CLASSPATH=build/classes/java/test'\n\
                 echo 'REWIND_TEST_JVM_ARGS_JSON=[]'\n\
                 echo 'REWIND_TEST_SYSPROPS_JSON={{}}'\n",
                sub = sub_dir.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&gradlew, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cli = RewindCli::<JvmCliExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--no-cache",
            "--agent-jar",
            agent_jar.to_str().unwrap(),
            "--gradle-task",
            ":subproject:test",
            "--jvm-arg",
            "-javaagent:agents/custom.jar=mode=fast,k=v/1",
            "--",
            "SubTest#m",
        ])
        .unwrap();
        let CliCommand::Check(check_args) = cli.command else {
            unreachable!();
        };
        let resolved = (JvmBackend { extra: cli.extra })
            .resolve_for_check_in(&check_args, 1_000_000, &root_canon)
            .unwrap();
        assert!(!is_uncacheable_inputs_hash(&resolved.inputs_hash));

        let mut req = dummy_run_request("SubTest#m");
        req.mode = RunMode::Check;
        let cmd = resolved
            .adapter
            .build_command(&req, &root_canon, &root_canon.join(".worker_config.json"))
            .unwrap();
        let expected_flag = format!("-javaagent:{}=mode=fast,k=v/1", real_extra.display());
        assert!(cmd.args.contains(&expected_flag), "{:?}", cmd.args);
        let fp1 = resolved.adapter.launch_fingerprint(&req);
        assert!(!is_uncacheable_inputs_hash(&fp1));

        let mut rec = dummy_run_record(&java_exe, &agent_jar);
        rec.runtime_version = resolved.runtime_version.clone();
        rec.target = resolved.target.clone();
        rec.max_steps = check_args.max_steps;
        rec.timeout_virtual_ns = 1_000_000;
        rec.timezone = resolved.timezone.clone();
        rec.locale = resolved.locale.clone();
        rec.inputs_hash = resolved.inputs_hash.clone();
        rec.command = std::iter::once(cmd.program.clone())
            .chain(cmd.args.clone())
            .collect();

        let plain = JvmBackend {
            extra: JvmCliExtra::default(),
        };

        // Mutating the decoy jar under CLI CWD must NOT affect inputs_hash or launch_fingerprint.
        write_fake_file(&decoy_extra, b"decoy-v2");
        let unchanged = plain
            .resolve_for_existing_detailed_in(&rec, &root_canon)
            .unwrap();
        assert_eq!(
            unchanged.inputs_hash.as_deref(),
            Some(resolved.inputs_hash.as_str())
        );
        assert_eq!(resolved.adapter.launch_fingerprint(&req), fp1);

        // Mutating the real additional -javaagent JAR MUST invalidate both inputs_hash and launch_fingerprint.
        write_fake_file(&real_extra, b"real-v2");
        let mutated = plain
            .resolve_for_existing_detailed_in(&rec, &root_canon)
            .unwrap();
        assert_ne!(
            mutated.inputs_hash.as_deref(),
            Some(resolved.inputs_hash.as_str())
        );
        assert!(
            detect_inputs_drift(&resolved.inputs_hash, mutated.inputs_hash.as_deref().unwrap())
                .is_some()
        );
        assert_ne!(resolved.adapter.launch_fingerprint(&req), fp1);

        // Removing the real additional -javaagent JAR marks both inputs_hash and launch_fingerprint uncacheable.
        std::fs::remove_file(&real_extra).unwrap();
        let missing = plain
            .resolve_for_existing_detailed_in(&rec, &root_canon)
            .unwrap();
        assert!(is_uncacheable_inputs_hash(missing.inputs_hash.as_deref().unwrap()));
        assert!(is_uncacheable_inputs_hash(&resolved.adapter.launch_fingerprint(&req)));
    }

    #[cfg(unix)]
    #[test]
    fn t_rust_01_hashes_and_launches_relative_class_summary_file_from_cli_and_env() {
        use crate::agent::tests::{
            write_executable_java_stub, write_fake_file, EnvVarGuard, TestTempDir,
        };
        use clap::Parser;
        use rewind_cli_common::cli::{CliCommand, RewindCli};
        use rewind_cli_common::commands::detect_inputs_drift;
        use rewind_core::runner::RunMode;
        use std::os::unix::fs::PermissionsExt;

        let _env = EnvVarGuard::acquire(&[
            "JAVA_HOME",
            "REWIND_SKIP_GRADLE_PROBE",
            "REWIND_CLASS_SUMMARY_FILE",
        ]);
        _env.remove("REWIND_SKIP_GRADLE_PROBE");
        _env.remove("REWIND_CLASS_SUMMARY_FILE");

        let root = TestTempDir::new("t-rust-01-class-summary");
        let root_canon = std::fs::canonicalize(root.path()).unwrap();
        let sub_dir = root_canon.join("subproject");
        let jdk_dir = root_canon.join("jdk");
        let java_exe = jdk_dir.join("bin/java");
        write_executable_java_stub(&java_exe, "21.0.5");
        _env.set("JAVA_HOME", &jdk_dir);

        let agent_jar = root_canon.join("agent.jar");
        write_fake_file(&agent_jar, b"PK\x03\x04agent");
        let decoy_summary = root_canon.join("summaries/app.bin");
        let real_summary = sub_dir.join("summaries/app.bin");
        write_fake_file(&decoy_summary, b"decoy-v1");
        write_fake_file(&real_summary, b"real-v1");
        write_fake_file(
            &sub_dir.join("build/classes/java/test/SubTest.class"),
            b"\xCA\xFE\xBA\xBE",
        );

        let gradlew = root_canon.join("gradlew");
        std::fs::write(
            &gradlew,
            format!(
                "#!/bin/sh\n\
                 echo 'REWIND_TEST_TASK_PATH=:subproject:test'\n\
                 echo 'REWIND_TEST_PROJECT_DIR={sub}'\n\
                 echo 'REWIND_TEST_WORKING_DIR={sub}'\n\
                 echo 'REWIND_TEST_CLASSES_DIRS=build/classes/java/test'\n\
                 echo 'REWIND_TEST_CLASSPATH=build/classes/java/test'\n\
                 echo 'REWIND_TEST_JVM_ARGS_JSON=[]'\n\
                 echo 'REWIND_TEST_SYSPROPS_JSON={{}}'\n",
                sub = sub_dir.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&gradlew, std::fs::Permissions::from_mode(0o755)).unwrap();

        // 1. `--class-summary-file summaries/app.bin` resolves relative to probe work_dir (`sub_dir`).
        let cli = RewindCli::<JvmCliExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--no-cache",
            "--agent-jar",
            agent_jar.to_str().unwrap(),
            "--gradle-task",
            ":subproject:test",
            "--class-summary-file",
            "summaries/app.bin",
            "--",
            "SubTest#m",
        ])
        .unwrap();
        let CliCommand::Check(check_args) = cli.command else {
            unreachable!();
        };
        let resolved = (JvmBackend { extra: cli.extra })
            .resolve_for_check_in(&check_args, 1_000_000, &root_canon)
            .unwrap();
        assert!(!is_uncacheable_inputs_hash(&resolved.inputs_hash));

        let mut req = dummy_run_request("SubTest#m");
        req.mode = RunMode::Check;
        let cmd = resolved
            .adapter
            .build_command(&req, &root_canon, &root_canon.join(".worker_config.json"))
            .unwrap();
        let expected_flag = format!("-Drewind.classSummaryFile={}", real_summary.display());
        assert!(cmd.args.contains(&expected_flag), "{:?}", cmd.args);
        let fp1 = resolved.adapter.launch_fingerprint(&req);
        assert!(!is_uncacheable_inputs_hash(&fp1));

        let mut rec = dummy_run_record(&java_exe, &agent_jar);
        rec.runtime_version = resolved.runtime_version.clone();
        rec.target = resolved.target.clone();
        rec.max_steps = check_args.max_steps;
        rec.timeout_virtual_ns = 1_000_000;
        rec.timezone = resolved.timezone.clone();
        rec.locale = resolved.locale.clone();
        rec.inputs_hash = resolved.inputs_hash.clone();
        rec.command = std::iter::once(cmd.program.clone())
            .chain(cmd.args.clone())
            .collect();

        let plain = JvmBackend {
            extra: JvmCliExtra::default(),
        };

        // Mutating the decoy summary file under CLI CWD must NOT affect hashes.
        write_fake_file(&decoy_summary, b"decoy-v2");
        let unchanged = plain
            .resolve_for_existing_detailed_in(&rec, &root_canon)
            .unwrap();
        assert_eq!(
            unchanged.inputs_hash.as_deref(),
            Some(resolved.inputs_hash.as_str())
        );
        assert_eq!(resolved.adapter.launch_fingerprint(&req), fp1);

        // Mutating the real summary file invalidates both inputs_hash and launch_fingerprint.
        write_fake_file(&real_summary, b"real-v2");
        let mutated = plain
            .resolve_for_existing_detailed_in(&rec, &root_canon)
            .unwrap();
        assert_ne!(
            mutated.inputs_hash.as_deref(),
            Some(resolved.inputs_hash.as_str())
        );
        assert!(
            detect_inputs_drift(&resolved.inputs_hash, mutated.inputs_hash.as_deref().unwrap())
                .is_some()
        );
        assert_ne!(resolved.adapter.launch_fingerprint(&req), fp1);

        // Removing the real summary file marks both inputs_hash and launch_fingerprint uncacheable.
        std::fs::remove_file(&real_summary).unwrap();
        let missing = plain
            .resolve_for_existing_detailed_in(&rec, &root_canon)
            .unwrap();
        assert!(is_uncacheable_inputs_hash(missing.inputs_hash.as_deref().unwrap()));
        assert!(is_uncacheable_inputs_hash(&resolved.adapter.launch_fingerprint(&req)));

        // 2. Same behavior when supplied via `REWIND_CLASS_SUMMARY_FILE` env var without CLI flag.
        write_fake_file(&real_summary, b"env-v1");
        _env.set(
            "REWIND_CLASS_SUMMARY_FILE",
            std::path::Path::new("summaries/app.bin"),
        );
        let env_cli = RewindCli::<JvmCliExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--no-cache",
            "--agent-jar",
            agent_jar.to_str().unwrap(),
            "--gradle-task",
            ":subproject:test",
            "--",
            "SubTest#m",
        ])
        .unwrap();
        let CliCommand::Check(env_check_args) = env_cli.command else {
            unreachable!();
        };
        let env_resolved = (JvmBackend { extra: env_cli.extra })
            .resolve_for_check_in(&env_check_args, 1_000_000, &root_canon)
            .unwrap();
        assert!(!is_uncacheable_inputs_hash(&env_resolved.inputs_hash));
        let env_fp1 = env_resolved.adapter.launch_fingerprint(&req);
        assert!(!is_uncacheable_inputs_hash(&env_fp1));
        write_fake_file(&real_summary, b"env-v2");
        let env_resolved2 = (JvmBackend {
            extra: JvmCliExtra {
                agent_jar: Some(agent_jar.clone()),
                gradle_task: Some(":subproject:test".to_string()),
                ..Default::default()
            },
        })
        .resolve_for_check_in(&env_check_args, 1_000_000, &root_canon)
        .unwrap();
        assert_ne!(env_resolved.inputs_hash, env_resolved2.inputs_hash);
        assert_ne!(env_fp1, env_resolved.adapter.launch_fingerprint(&req));
    }

    fn build_stored_jar_for_lib_test(entries: &[(&str, &[u8])]) -> Vec<u8> {
        struct CdMeta {
            name: Vec<u8>,
            crc: u32,
            size: u32,
            offset: u32,
        }
        let mut out = Vec::new();
        let mut cds = Vec::new();
        for (name, data) in entries {
            let name_bytes = name.as_bytes();
            let crc = rewind_core::artifact_diff::crc32_ieee(data);
            let size = data.len() as u32;
            let offset = out.len() as u32;
            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(data);
            cds.push(CdMeta {
                name: name_bytes.to_vec(),
                crc,
                size,
                offset,
            });
        }
        let cd_offset = out.len() as u32;
        for cd in &cds {
            out.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&cd.crc.to_le_bytes());
            out.extend_from_slice(&cd.size.to_le_bytes());
            out.extend_from_slice(&cd.size.to_le_bytes());
            out.extend_from_slice(&(cd.name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&cd.offset.to_le_bytes());
            out.extend_from_slice(&cd.name);
        }
        let cd_size = (out.len() as u32) - cd_offset;
        let count = cds.len() as u16;
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[cfg(unix)]
    #[test]
    fn u_rust_01_u_rust_02_u_rust_03_jvm_backend_tracks_manifest_classpath_bootclasspath_and_argfile_agents() {
        use crate::agent::tests::{
            write_executable_java_stub, write_fake_file, EnvVarGuard, TestTempDir,
        };
        use clap::Parser;
        use rewind_cli_common::cli::{CliCommand, RewindCli};
        use rewind_cli_common::commands::detect_inputs_drift;
        use rewind_core::runner::RunMode;
        use std::os::unix::fs::PermissionsExt;

        let _env = EnvVarGuard::acquire(&[
            "JAVA_HOME",
            "REWIND_SKIP_GRADLE_PROBE",
            "JAVA_TOOL_OPTIONS",
            "_JAVA_OPTIONS",
            "JDK_JAVA_OPTIONS",
        ]);
        _env.remove("REWIND_SKIP_GRADLE_PROBE");
        _env.remove("JAVA_TOOL_OPTIONS");
        _env.remove("_JAVA_OPTIONS");
        _env.remove("JDK_JAVA_OPTIONS");

        let root = TestTempDir::new("u-rust-01-02-03-backend");
        let root_canon = std::fs::canonicalize(root.path()).unwrap();
        let sub_dir = root_canon.join("subproject");
        let jdk_dir = root_canon.join("jdk");
        let java_exe = jdk_dir.join("bin/java");
        write_executable_java_stub(&java_exe, "21.0.5");
        _env.set("JAVA_HOME", &jdk_dir);

        let agent_jar = root_canon.join("agent.jar");
        write_fake_file(&agent_jar, b"PK\x03\x04agent");

        // Manifest Class-Path dependency referenced by main.jar.
        let cp_dep = sub_dir.join("libs/dep.jar");
        write_fake_file(&cp_dep, &build_stored_jar_for_lib_test(&[("D.class", b"dep-v1")]));
        let main_jar = sub_dir.join("main.jar");
        write_fake_file(
            &main_jar,
            &build_stored_jar_for_lib_test(&[(
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nClass-Path: libs/dep.jar\r\n",
            )]),
        );

        let boot_jar = sub_dir.join("boot/patch.jar");
        let argfile_agent = sub_dir.join("agents/inside.jar");
        write_fake_file(&boot_jar, b"PK\x03\x04boot-v1");
        write_fake_file(&argfile_agent, b"PK\x03\x04inside-v1");
        let argfile = sub_dir.join("opts.args");
        write_fake_file(&argfile, b"-javaagent:agents/inside.jar=opt=1\n");

        let gradlew = root_canon.join("gradlew");
        std::fs::write(
            &gradlew,
            format!(
                "#!/bin/sh\n\
                 echo 'REWIND_TEST_TASK_PATH=:subproject:test'\n\
                 echo 'REWIND_TEST_PROJECT_DIR={sub}'\n\
                 echo 'REWIND_TEST_WORKING_DIR={sub}'\n\
                 echo 'REWIND_TEST_CLASSES_DIRS=main.jar'\n\
                 echo 'REWIND_TEST_CLASSPATH=main.jar'\n\
                 echo 'REWIND_TEST_JVM_ARGS_JSON=[]'\n\
                 echo 'REWIND_TEST_SYSPROPS_JSON={{}}'\n",
                sub = sub_dir.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&gradlew, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cli = RewindCli::<JvmCliExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--no-cache",
            "--agent-jar",
            agent_jar.to_str().unwrap(),
            "--gradle-task",
            ":subproject:test",
            "--jvm-arg",
            "-Xbootclasspath/a:boot/patch.jar",
            "--jvm-arg",
            "@opts.args",
            "--",
            "SubTest#m",
        ])
        .unwrap();
        let CliCommand::Check(check_args) = cli.command else {
            unreachable!();
        };
        let resolved = (JvmBackend { extra: cli.extra })
            .resolve_for_check_in(&check_args, 1_000_000, &root_canon)
            .unwrap();
        assert!(!is_uncacheable_inputs_hash(&resolved.inputs_hash));

        let mut req = dummy_run_request("SubTest#m");
        req.mode = RunMode::Check;
        let cmd = resolved
            .adapter
            .build_command(&req, &root_canon, &root_canon.join(".worker_config.json"))
            .unwrap();
        let fp1 = resolved.adapter.launch_fingerprint(&req);
        assert!(!is_uncacheable_inputs_hash(&fp1));

        let mut rec = dummy_run_record(&java_exe, &agent_jar);
        rec.runtime_version = resolved.runtime_version.clone();
        rec.target = resolved.target.clone();
        rec.max_steps = check_args.max_steps;
        rec.timeout_virtual_ns = 1_000_000;
        rec.timezone = resolved.timezone.clone();
        rec.locale = resolved.locale.clone();
        rec.inputs_hash = resolved.inputs_hash.clone();
        rec.command = std::iter::once(cmd.program.clone())
            .chain(cmd.args.clone())
            .collect();

        let plain = JvmBackend {
            extra: JvmCliExtra::default(),
        };

        // 1. Mutating manifest Class-Path dep invalidates inputs_hash.
        write_fake_file(&cp_dep, &build_stored_jar_for_lib_test(&[("D.class", b"dep-v2")]));
        let m1 = plain.resolve_for_existing_detailed_in(&rec, &root_canon).unwrap();
        assert_ne!(m1.inputs_hash.as_deref(), Some(resolved.inputs_hash.as_str()));
        assert!(detect_inputs_drift(&resolved.inputs_hash, m1.inputs_hash.as_deref().unwrap()).is_some());

        // 2. Mutating -Xbootclasspath/a JAR invalidates both inputs_hash and launch_fingerprint.
        write_fake_file(&boot_jar, b"PK\x03\x04boot-v2");
        let m2 = plain.resolve_for_existing_detailed_in(&rec, &root_canon).unwrap();
        assert_ne!(m2.inputs_hash, m1.inputs_hash);
        let fp2 = resolved.adapter.launch_fingerprint(&req);
        assert_ne!(fp1, fp2);

        // 3. Mutating -javaagent JAR inside @opts.args invalidates both inputs_hash and launch_fingerprint.
        write_fake_file(&argfile_agent, b"PK\x03\x04inside-v2");
        let m3 = plain.resolve_for_existing_detailed_in(&rec, &root_canon).unwrap();
        assert_ne!(m3.inputs_hash, m2.inputs_hash);
        let fp3 = resolved.adapter.launch_fingerprint(&req);
        assert_ne!(fp2, fp3);
    }

    #[cfg(unix)]
    #[test]
    fn v_rust_03_jvm_backend_tracks_module_path_and_upgrade_module_path_end_to_end() {
        use crate::agent::tests::{
            write_executable_java_stub, write_fake_file, EnvVarGuard, TestTempDir,
        };
        use clap::Parser;
        use rewind_cli_common::cli::{CliCommand, RewindCli};
        use rewind_cli_common::commands::detect_inputs_drift;
        use rewind_core::runner::RunMode;
        use std::os::unix::fs::PermissionsExt;

        let _env = EnvVarGuard::acquire(&[
            "JAVA_HOME",
            "REWIND_SKIP_GRADLE_PROBE",
            "JAVA_TOOL_OPTIONS",
            "_JAVA_OPTIONS",
            "JDK_JAVA_OPTIONS",
        ]);
        _env.remove("REWIND_SKIP_GRADLE_PROBE");
        _env.remove("JAVA_TOOL_OPTIONS");
        _env.remove("_JAVA_OPTIONS");
        _env.remove("JDK_JAVA_OPTIONS");

        let root = TestTempDir::new("v-rust-03-backend");
        let root_canon = std::fs::canonicalize(root.path()).unwrap();
        let sub_dir = root_canon.join("subproject");
        let jdk_dir = root_canon.join("jdk");
        let java_exe = jdk_dir.join("bin/java");
        write_executable_java_stub(&java_exe, "21.0.5");
        _env.set("JAVA_HOME", &jdk_dir);

        let agent_jar = root_canon.join("agent.jar");
        write_fake_file(&agent_jar, b"PK\x03\x04agent");
        let main_jar = sub_dir.join("main.jar");
        write_fake_file(&main_jar, &build_stored_jar_for_lib_test(&[("A.class", b"a1")]));

        let mod_jar = sub_dir.join("mods/service.jar");
        let p_mod_class = sub_dir.join("pmods/com/example/M.class");
        let upgrade_jar = sub_dir.join("up/upgrade.jar");
        write_fake_file(&mod_jar, b"PK\x03\x04mod-v1");
        write_fake_file(&p_mod_class, b"cls-v1");
        write_fake_file(&upgrade_jar, b"PK\x03\x04up-v1");

        let gradlew = root_canon.join("gradlew");
        std::fs::write(
            &gradlew,
            format!(
                "#!/bin/sh\n\
                 echo 'REWIND_TEST_TASK_PATH=:subproject:test'\n\
                 echo 'REWIND_TEST_PROJECT_DIR={sub}'\n\
                 echo 'REWIND_TEST_WORKING_DIR={sub}'\n\
                 echo 'REWIND_TEST_CLASSES_DIRS=main.jar'\n\
                 echo 'REWIND_TEST_CLASSPATH=main.jar'\n\
                 echo 'REWIND_TEST_JVM_ARGS_JSON=[]'\n\
                 echo 'REWIND_TEST_SYSPROPS_JSON={{}}'\n",
                sub = sub_dir.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&gradlew, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cli = RewindCli::<JvmCliExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--no-cache",
            "--agent-jar",
            agent_jar.to_str().unwrap(),
            "--gradle-task",
            ":subproject:test",
            "--jvm-arg",
            "--module-path=mods/service.jar",
            "--jvm-arg",
            "-p",
            "--jvm-arg",
            "pmods",
            "--jvm-arg",
            "--upgrade-module-path",
            "--jvm-arg",
            "up/upgrade.jar",
            "--",
            "SubTest#m",
        ])
        .unwrap();
        let CliCommand::Check(check_args) = cli.command else {
            unreachable!();
        };
        let resolved = (JvmBackend { extra: cli.extra })
            .resolve_for_check_in(&check_args, 1_000_000, &root_canon)
            .unwrap();
        assert!(!is_uncacheable_inputs_hash(&resolved.inputs_hash));

        let mut req = dummy_run_request("SubTest#m");
        req.mode = RunMode::Check;
        let cmd = resolved
            .adapter
            .build_command(&req, &root_canon, &root_canon.join(".worker_config.json"))
            .unwrap();
        let fp1 = resolved.adapter.launch_fingerprint(&req);
        assert!(!is_uncacheable_inputs_hash(&fp1));

        let mut rec = dummy_run_record(&java_exe, &agent_jar);
        rec.runtime_version = resolved.runtime_version.clone();
        rec.target = resolved.target.clone();
        rec.max_steps = check_args.max_steps;
        rec.timeout_virtual_ns = 1_000_000;
        rec.timezone = resolved.timezone.clone();
        rec.locale = resolved.locale.clone();
        rec.inputs_hash = resolved.inputs_hash.clone();
        rec.command = std::iter::once(cmd.program.clone())
            .chain(cmd.args.clone())
            .collect();

        let plain = JvmBackend {
            extra: JvmCliExtra::default(),
        };

        // 1. Mutating --module-path=mods/service.jar invalidates both inputs_hash and launch_fingerprint.
        write_fake_file(&mod_jar, b"PK\x03\x04mod-v2");
        let m1 = plain.resolve_for_existing_detailed_in(&rec, &root_canon).unwrap();
        assert_ne!(m1.inputs_hash.as_deref(), Some(resolved.inputs_hash.as_str()));
        assert!(detect_inputs_drift(&resolved.inputs_hash, m1.inputs_hash.as_deref().unwrap()).is_some());
        let fp2 = resolved.adapter.launch_fingerprint(&req);
        assert_ne!(fp1, fp2);

        // 2. Mutating `-p pmods` directory file invalidates both inputs_hash and launch_fingerprint.
        write_fake_file(&p_mod_class, b"cls-v2");
        let m2 = plain.resolve_for_existing_detailed_in(&rec, &root_canon).unwrap();
        assert_ne!(m2.inputs_hash, m1.inputs_hash);
        let fp3 = resolved.adapter.launch_fingerprint(&req);
        assert_ne!(fp2, fp3);

        // 3. Mutating `--upgrade-module-path up/upgrade.jar` invalidates both inputs_hash and launch_fingerprint.
        write_fake_file(&upgrade_jar, b"PK\x03\x04up-v2");
        let m3 = plain.resolve_for_existing_detailed_in(&rec, &root_canon).unwrap();
        assert_ne!(m3.inputs_hash, m2.inputs_hash);
        let fp4 = resolved.adapter.launch_fingerprint(&req);
        assert_ne!(fp3, fp4);
    }

    #[cfg(unix)]
    #[test]
    fn w_rust_01_w_rust_02_jvm_backend_tracks_patch_module_and_agent_manifest_classpath() {
        use crate::agent::tests::{
            write_executable_java_stub, write_fake_file, EnvVarGuard, TestTempDir,
        };
        use clap::Parser;
        use rewind_cli_common::cli::{CliCommand, RewindCli};
        use rewind_cli_common::commands::detect_inputs_drift;
        use rewind_core::runner::RunMode;
        use std::os::unix::fs::PermissionsExt;

        let _env = EnvVarGuard::acquire(&[
            "JAVA_HOME",
            "REWIND_SKIP_GRADLE_PROBE",
            "JAVA_TOOL_OPTIONS",
            "_JAVA_OPTIONS",
            "JDK_JAVA_OPTIONS",
        ]);
        _env.remove("REWIND_SKIP_GRADLE_PROBE");
        _env.remove("JAVA_TOOL_OPTIONS");
        _env.remove("_JAVA_OPTIONS");
        _env.remove("JDK_JAVA_OPTIONS");

        let root = TestTempDir::new("w-rust-01-02-backend");
        let root_canon = std::fs::canonicalize(root.path()).unwrap();
        let sub_dir = root_canon.join("subproject");
        let jdk_dir = root_canon.join("jdk");
        let java_exe = jdk_dir.join("bin/java");
        write_executable_java_stub(&java_exe, "21.0.5");
        _env.set("JAVA_HOME", &jdk_dir);

        let agent_jar = root_canon.join("agent.jar");
        write_fake_file(&agent_jar, b"PK\x03\x04agent");
        let main_jar = sub_dir.join("main.jar");
        write_fake_file(&main_jar, &build_stored_jar_for_lib_test(&[("A.class", b"a1")]));

        let patch_jar = sub_dir.join("patches/base.jar");
        let patch_dir_cls = sub_dir.join("patches/dir/java/sql/Extra.class");
        let extra_agent = sub_dir.join("agents/custom.jar");
        let extra_agent_dep = sub_dir.join("agents/libs/agent-dep.jar");
        write_fake_file(&patch_jar, b"PK\x03\x04patch-v1");
        write_fake_file(&patch_dir_cls, b"extra-v1");
        write_fake_file(
            &extra_agent_dep,
            &build_stored_jar_for_lib_test(&[("D.class", b"dep-v1")]),
        );
        write_fake_file(
            &extra_agent,
            &build_stored_jar_for_lib_test(&[(
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nClass-Path: libs/agent-dep.jar\r\n",
            )]),
        );

        let gradlew = root_canon.join("gradlew");
        std::fs::write(
            &gradlew,
            format!(
                "#!/bin/sh\n\
                 echo 'REWIND_TEST_TASK_PATH=:subproject:test'\n\
                 echo 'REWIND_TEST_PROJECT_DIR={sub}'\n\
                 echo 'REWIND_TEST_WORKING_DIR={sub}'\n\
                 echo 'REWIND_TEST_CLASSES_DIRS=main.jar'\n\
                 echo 'REWIND_TEST_CLASSPATH=main.jar'\n\
                 echo 'REWIND_TEST_JVM_ARGS_JSON=[]'\n\
                 echo 'REWIND_TEST_SYSPROPS_JSON={{}}'\n",
                sub = sub_dir.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&gradlew, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cli = RewindCli::<JvmCliExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--no-cache",
            "--agent-jar",
            agent_jar.to_str().unwrap(),
            "--gradle-task",
            ":subproject:test",
            "--jvm-arg",
            "--patch-module=java.base=patches/base.jar",
            "--jvm-arg",
            "--patch-module",
            "--jvm-arg",
            "java.sql=patches/dir",
            "--jvm-arg",
            "-javaagent:agents/custom.jar=mode=1",
            "--",
            "SubTest#m",
        ])
        .unwrap();
        let CliCommand::Check(check_args) = cli.command else {
            unreachable!();
        };
        let resolved = (JvmBackend { extra: cli.extra })
            .resolve_for_check_in(&check_args, 1_000_000, &root_canon)
            .unwrap();
        assert!(!is_uncacheable_inputs_hash(&resolved.inputs_hash));

        let mut req = dummy_run_request("SubTest#m");
        req.mode = RunMode::Check;
        let cmd = resolved
            .adapter
            .build_command(&req, &root_canon, &root_canon.join(".worker_config.json"))
            .unwrap();
        let fp1 = resolved.adapter.launch_fingerprint(&req);
        assert!(!is_uncacheable_inputs_hash(&fp1));

        let mut rec = dummy_run_record(&java_exe, &agent_jar);
        rec.runtime_version = resolved.runtime_version.clone();
        rec.target = resolved.target.clone();
        rec.max_steps = check_args.max_steps;
        rec.timeout_virtual_ns = 1_000_000;
        rec.timezone = resolved.timezone.clone();
        rec.locale = resolved.locale.clone();
        rec.inputs_hash = resolved.inputs_hash.clone();
        rec.command = std::iter::once(cmd.program.clone())
            .chain(cmd.args.clone())
            .collect();

        let plain = JvmBackend {
            extra: JvmCliExtra::default(),
        };

        // W-RUST-01: mutating inline --patch-module JAR invalidates inputs_hash and launch_fingerprint.
        write_fake_file(&patch_jar, b"PK\x03\x04patch-v2");
        let m1 = plain.resolve_for_existing_detailed_in(&rec, &root_canon).unwrap();
        assert_ne!(m1.inputs_hash.as_deref(), Some(resolved.inputs_hash.as_str()));
        assert!(detect_inputs_drift(&resolved.inputs_hash, m1.inputs_hash.as_deref().unwrap()).is_some());
        let fp2 = resolved.adapter.launch_fingerprint(&req);
        assert_ne!(fp1, fp2);

        // W-RUST-01: mutating two-token --patch-module dir invalidates inputs_hash and launch_fingerprint.
        write_fake_file(&patch_dir_cls, b"extra-v2");
        let m2 = plain.resolve_for_existing_detailed_in(&rec, &root_canon).unwrap();
        assert_ne!(m2.inputs_hash, m1.inputs_hash);
        let fp3 = resolved.adapter.launch_fingerprint(&req);
        assert_ne!(fp2, fp3);

        // W-RUST-02: mutating -javaagent manifest Class-Path dep invalidates inputs_hash and launch_fingerprint.
        write_fake_file(
            &extra_agent_dep,
            &build_stored_jar_for_lib_test(&[("D.class", b"dep-v2")]),
        );
        let m3 = plain.resolve_for_existing_detailed_in(&rec, &root_canon).unwrap();
        assert_ne!(m3.inputs_hash, m2.inputs_hash);
        let fp4 = resolved.adapter.launch_fingerprint(&req);
        assert_ne!(fp3, fp4);
    }

    #[cfg(unix)]
    #[test]
    fn y_rust_03_jvm_backend_tracks_xx_flags_file_end_to_end() {
        use crate::agent::tests::{
            write_executable_java_stub, write_fake_file, EnvVarGuard, TestTempDir,
        };
        use clap::Parser;
        use rewind_cli_common::cli::{CliCommand, RewindCli};
        use rewind_cli_common::commands::detect_inputs_drift;
        use rewind_core::runner::RunMode;
        use std::os::unix::fs::PermissionsExt;

        let _env = EnvVarGuard::acquire(&[
            "JAVA_HOME",
            "REWIND_SKIP_GRADLE_PROBE",
            "JAVA_TOOL_OPTIONS",
            "_JAVA_OPTIONS",
            "JDK_JAVA_OPTIONS",
        ]);
        _env.remove("REWIND_SKIP_GRADLE_PROBE");
        _env.remove("JAVA_TOOL_OPTIONS");
        _env.remove("_JAVA_OPTIONS");
        _env.remove("JDK_JAVA_OPTIONS");

        let root = TestTempDir::new("y-rust-03-backend");
        let root_canon = std::fs::canonicalize(root.path()).unwrap();
        let sub_dir = root_canon.join("subproject");
        let jdk_dir = root_canon.join("jdk");
        let java_exe = jdk_dir.join("bin/java");
        write_executable_java_stub(&java_exe, "21.0.5");
        _env.set("JAVA_HOME", &jdk_dir);

        let agent_jar = root_canon.join("agent.jar");
        write_fake_file(&agent_jar, b"PK\x03\x04agent");
        let main_jar = sub_dir.join("main.jar");
        write_fake_file(&main_jar, &build_stored_jar_for_lib_test(&[("A.class", b"a1")]));

        let flags_file = sub_dir.join("conf/app.flags");
        write_fake_file(&flags_file, b"+UseSerialGC\n-UsePerfData\n");

        let gradlew = root_canon.join("gradlew");
        std::fs::write(
            &gradlew,
            format!(
                "#!/bin/sh\n\
                 echo 'REWIND_TEST_TASK_PATH=:subproject:test'\n\
                 echo 'REWIND_TEST_PROJECT_DIR={sub}'\n\
                 echo 'REWIND_TEST_WORKING_DIR={sub}'\n\
                 echo 'REWIND_TEST_CLASSES_DIRS=main.jar'\n\
                 echo 'REWIND_TEST_CLASSPATH=main.jar'\n\
                 echo 'REWIND_TEST_JVM_ARGS_JSON=[]'\n\
                 echo 'REWIND_TEST_SYSPROPS_JSON={{}}'\n",
                sub = sub_dir.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&gradlew, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cli = RewindCli::<JvmCliExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--no-cache",
            "--agent-jar",
            agent_jar.to_str().unwrap(),
            "--gradle-task",
            ":subproject:test",
            "--jvm-arg",
            "-XX:Flags=conf/app.flags",
            "--",
            "SubTest#m",
        ])
        .unwrap();
        let CliCommand::Check(check_args) = cli.command else {
            unreachable!();
        };
        let resolved = (JvmBackend { extra: cli.extra })
            .resolve_for_check_in(&check_args, 1_000_000, &root_canon)
            .unwrap();
        assert!(!is_uncacheable_inputs_hash(&resolved.inputs_hash));

        let mut req = dummy_run_request("SubTest#m");
        req.mode = RunMode::Check;
        let cmd = resolved
            .adapter
            .build_command(&req, &root_canon, &root_canon.join(".worker_config.json"))
            .unwrap();
        let fp1 = resolved.adapter.launch_fingerprint(&req);
        assert!(!is_uncacheable_inputs_hash(&fp1));

        let mut rec = dummy_run_record(&java_exe, &agent_jar);
        rec.runtime_version = resolved.runtime_version.clone();
        rec.target = resolved.target.clone();
        rec.max_steps = check_args.max_steps;
        rec.timeout_virtual_ns = 1_000_000;
        rec.timezone = resolved.timezone.clone();
        rec.locale = resolved.locale.clone();
        rec.inputs_hash = resolved.inputs_hash.clone();
        rec.command = std::iter::once(cmd.program.clone())
            .chain(cmd.args.clone())
            .collect();

        let plain = JvmBackend {
            extra: JvmCliExtra::default(),
        };

        // Mutating relative -XX:Flags= file invalidates both inputs_hash and launch_fingerprint.
        write_fake_file(&flags_file, b"+UseSerialGC\n+UsePerfData\n");
        let m1 = plain.resolve_for_existing_detailed_in(&rec, &root_canon).unwrap();
        assert_ne!(m1.inputs_hash.as_deref(), Some(resolved.inputs_hash.as_str()));
        assert!(detect_inputs_drift(&resolved.inputs_hash, m1.inputs_hash.as_deref().unwrap()).is_some());
        let fp2 = resolved.adapter.launch_fingerprint(&req);
        assert_ne!(fp1, fp2);

        // Removing the referenced flags file marks both inputs_hash and launch_fingerprint uncacheable.
        std::fs::remove_file(&flags_file).unwrap();
        let m_missing = plain.resolve_for_existing_detailed_in(&rec, &root_canon).unwrap();
        assert!(is_uncacheable_inputs_hash(m_missing.inputs_hash.as_deref().unwrap()));
        assert!(is_uncacheable_inputs_hash(&resolved.adapter.launch_fingerprint(&req)));
    }

    #[cfg(unix)]
    #[test]
    fn ac_rust_03_jvm_backend_multi_hash_targets_trigger_order_triage_as_suite() {
        use crate::agent::tests::{
            write_executable_java_stub, write_fake_file, EnvVarGuard, TestTempDir,
        };
        use clap::Parser;
        use rewind_cli_common::cli::{CliCommand, RewindCli};
        use rewind_core::runner::{RunMode, RunRequest, WorkerAdapter, WorkerCommand};
        use rewind_core::schema::{PerturbationConfig, StrategyKind};
        use rewind_core::store::RunStore;
        use rewind_core::triage::{run_triage, TriageCategory, TriageRequest};

        let _env = EnvVarGuard::acquire(&["JAVA_HOME", "REWIND_AGENT_JAR"]);
        let root = TestTempDir::new("ac_rust_03_jvm_suite");
        let root_canon = std::fs::canonicalize(root.path()).unwrap();
        let jdk_dir = root_canon.join("jdk");
        let java_exe = jdk_dir.join("bin/java");
        write_executable_java_stub(&java_exe, "21.0.5");
        _env.set("JAVA_HOME", &jdk_dir);
        let agent_jar = root_canon.join("agent.jar");
        write_fake_file(&agent_jar, b"PK\x03\x04agent");
        let classes = root_canon.join("classes");
        std::fs::create_dir_all(&classes).unwrap();

        let cli = RewindCli::<JvmCliExtra>::try_parse_from([
            "rewindjvm",
            "--cp",
            classes.to_str().unwrap(),
            "--agent-jar",
            agent_jar.to_str().unwrap(),
            "--junit",
            "check",
            "--",
            "com.example.Suite#testOne",
            "com.example.Suite#testTwo",
        ])
        .unwrap();
        let CliCommand::Check(check_args) = cli.command else {
            unreachable!();
        };
        let backend = JvmBackend { extra: cli.extra };
        let resolved = backend
            .resolve_for_check_in(&check_args, 30_000_000_000, &root_canon)
            .unwrap();
        assert_eq!(
            resolved.target,
            "com.example.Suite#testOne com.example.Suite#testTwo"
        );
        assert_eq!(resolved.target_kind, "junit");

        struct JvmSeedFlipAdapter {
            cwd: std::path::PathBuf,
        }
        impl WorkerAdapter for JvmSeedFlipAdapter {
            fn build_command(
                &self,
                req: &RunRequest,
                _run_dir: &std::path::Path,
                _config_path: &std::path::Path,
            ) -> Result<WorkerCommand> {
                let fail = req.perturbations.test_order_seed == Some(1);
                let script = if fail {
                    r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
{"step":1,"t":10,"tid":"T0","kind":"STEP","op":"line","loc":"Suite.java:10","res":"","detail":""}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":10,"failure":{"kind":"assertion","message":"order flip","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}
EOF
exit 1
"#
                } else {
                    r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
{"step":1,"t":10,"tid":"T0","kind":"STEP","op":"line","loc":"Suite.java:10","res":"","detail":""}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":10,"failure":null}
EOF
exit 0
"#
                };
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: Some(self.cwd.clone()),
                })
            }
        }

        let base_req = RunRequest {
            runtime: resolved.runtime,
            target: resolved.target,
            mode: RunMode::Check,
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 30_000_000_000,
            debug: false,
            inputs_hash: resolved.inputs_hash,
            runtime_version: resolved.runtime_version,
            unmanaged_block_ms: 2000,
            target_kind: resolved.target_kind,
            preempt_on: resolved.preempt_on,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".to_string(),
            virtual_cpus: resolved.virtual_cpus,
            timezone: resolved.timezone,
            locale: resolved.locale,
            perturbations: PerturbationConfig::default(),
            pct_horizon: None,
            conflict_sites: Vec::new(),
            first_concurrent_step: None,
            last_concurrent_step: None,
            pass_fast: false,
            no_cache: true,
            wall_timeout_ms: 5000,
            forced_step: None,
            forced_tid: None,
            record_branch_points: false,
            port_isolation: false,
            port_range_base: None,
            port_range_size: None,
            netns: false,
            snapshot: rewind_core::snapshot::SnapshotRunConfig::default(),
            no_warm_pool: false,
        };
        let mut triage_req = TriageRequest::new(base_req, root_canon.clone());
        triage_req.suite_tests = check_args.target.clone();
        let store = RunStore::new(root_canon.join("runs"));
        let report =
            run_triage(&store, &JvmSeedFlipAdapter { cwd: root_canon }, &triage_req).unwrap();
        assert_eq!(report.category, TriageCategory::OrderDependency);
        assert!(report.order_dependent);
        assert_eq!(report.runs_executed, 2);
    }

    #[cfg(unix)]
    #[test]
    fn af_rust_05_replay_preserves_explicit_user_byte_buddy_agent_and_strips_auto_injected() {
        use crate::agent::tests::{
            write_executable_java_stub, write_fake_file, EnvVarGuard, TestTempDir,
        };
        use clap::Parser;
        use rewind_cli_common::cli::{CliCommand, RewindCli};
        use rewind_core::runner::{RunMode, RunRequest};
        use rewind_core::schema::{RunStatus, StrategyKind};

        let _env = EnvVarGuard::acquire(&["JAVA_HOME", "REWIND_SKIP_GRADLE_PROBE"]);
        _env.remove("REWIND_SKIP_GRADLE_PROBE");

        let root = TestTempDir::new("af-rust-05-bb-replay");
        let root_canon = std::fs::canonicalize(root.path()).unwrap();
        let fake_java = root_canon.join("bin/java");
        write_executable_java_stub(&fake_java, "21.0.5");
        _env.set("JAVA_HOME", &root_canon);

        let agent_jar = root_canon.join("agents/rewind-agent-all.jar");
        let cp_dir = root_canon.join("classes");
        let custom_bb = root_canon.join("custom/byte-buddy-agent-1.14.17.jar");
        let cp_bb = root_canon.join("m2/byte-buddy-agent-1.14.17.jar");
        std::fs::create_dir_all(&cp_dir).unwrap();

        let bb_bytes = build_stored_jar_for_lib_test(&[(
            "META-INF/MANIFEST.MF",
            b"Manifest-Version: 1.0\r\nPremain-Class: net.bytebuddy.agent.Installer\r\n",
        )]);
        write_fake_file(&agent_jar, b"rewind-agent");
        write_fake_file(&custom_bb, &bb_bytes);
        write_fake_file(&cp_bb, &bb_bytes);

        // 1. `parse_recorded_command` preserves explicit user Byte Buddy agent after Rewind flags
        //    and `-Drewind.classpathOrigin=cp`, while stripping auto-injected one at position 1.
        let explicit_flag = format!("-javaagent:{}=mode=custom", custom_bb.display());
        let recorded_user_cmd = vec![
            fake_java.to_string_lossy().into_owned(),
            format!("-javaagent:{}", agent_jar.display()),
            "-Drewind.granularity=full".to_string(),
            "-Drewind.classpathOrigin=cp".to_string(),
            explicit_flag.clone(),
            "-cp".to_string(),
            format!("{}:{}", cp_dir.display(), cp_bb.display()),
            "dev.rewind.agent.RewindRunner".to_string(),
        ];
        let parsed_user = parse_recorded_command(&recorded_user_cmd);
        assert_eq!(parsed_user.agent, Some(agent_jar.clone()));
        assert!(
            parsed_user.jvm_args.contains(&explicit_flag),
            "explicit user Byte Buddy agent must be preserved in jvm_args: {:?}",
            parsed_user.jvm_args
        );
        assert!(
            parsed_user.cli_jvm_args_after_origin.contains(&explicit_flag),
            "explicit user Byte Buddy agent must be preserved in cli_jvm_args_after_origin: {:?}",
            parsed_user.cli_jvm_args_after_origin
        );

        let recorded_auto_cmd = vec![
            fake_java.to_string_lossy().into_owned(),
            format!("-javaagent:{}", agent_jar.display()),
            format!("-javaagent:{}", cp_bb.display()),
            "-Drewind.autoByteBuddyAgent=true".to_string(),
            "-Drewind.granularity=full".to_string(),
            "-Drewind.classpathOrigin=cp".to_string(),
            "-Xmx256m".to_string(),
            "-cp".to_string(),
            format!("{}:{}", cp_dir.display(), cp_bb.display()),
            "dev.rewind.agent.RewindRunner".to_string(),
        ];
        let parsed_auto = parse_recorded_command(&recorded_auto_cmd);
        assert_eq!(parsed_auto.agent, Some(agent_jar.clone()));
        assert!(
            !parsed_auto
                .jvm_args
                .iter()
                .any(|a| a.starts_with("-javaagent:") || a == "-Drewind.autoByteBuddyAgent=true"),
            "auto-injected Byte Buddy agent and marker must be stripped: {:?}",
            parsed_auto.jvm_args
        );
        assert!(parsed_auto.jvm_args.contains(&"-Xmx256m".to_string()));

        // 2. End-to-end check -> build_command -> RunRecord -> resolve_for_existing_detailed_in ->
        //    replay build_command preserves explicit user Byte Buddy agent (even with no `=opts` and
        //    even when the JAR is also on the classpath) and keeps zero inputsHash drift.
        let cp_str = format!("{}:{}", cp_dir.display(), cp_bb.display());
        let user_bb_no_opts = format!("-javaagent:{}", cp_bb.display());
        let cli = RewindCli::<JvmCliExtra>::try_parse_from([
            "rewindjvm",
            "--agent-jar",
            agent_jar.to_str().unwrap(),
            "--cp",
            cp_str.as_str(),
            "--jvm-arg",
            user_bb_no_opts.as_str(),
            "check",
            "com.example.AppTest#testIt",
        ])
        .unwrap();
        let CliCommand::Check(check_args) = cli.command else {
            unreachable!();
        };
        let backend = JvmBackend { extra: cli.extra };

        let resolved = backend
            .resolve_for_check_in(&check_args, 30_000_000_000, &root_canon)
            .unwrap();
        let req = RunRequest {
            runtime: RuntimeKind::Jvm,
            target: resolved.target.clone(),
            mode: RunMode::Check,
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: check_args.max_steps,
            timeout_virtual_ns: 30_000_000_000,
            debug: false,
            inputs_hash: resolved.inputs_hash.clone(),
            runtime_version: "21.0.5".to_string(),
            unmanaged_block_ms: 2000,
            target_kind: resolved.target_kind.clone(),
            preempt_on: resolved.preempt_on.clone(),
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".to_string(),
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
            perturbations: resolved.perturbations.clone(),
            pct_horizon: None,
            conflict_sites: Vec::new(),
            first_concurrent_step: None,
            last_concurrent_step: None,
            pass_fast: false,
            no_cache: false,
            wall_timeout_ms: rewind_core::schema::DEFAULT_WALL_TIMEOUT_MS,
            forced_step: None,
            forced_tid: None,
            record_branch_points: false,
            port_isolation: false,
            port_range_base: None,
            port_range_size: None,
            netns: false,
            snapshot: rewind_core::snapshot::SnapshotRunConfig::default(),
            no_warm_pool: false,
        };
        let run_dir = root_canon.join("run1");
        std::fs::create_dir_all(&run_dir).unwrap();
        let orig_cmd = resolved
            .adapter
            .build_command(&req, &run_dir, &run_dir.join(".worker_config.json"))
            .unwrap();
        assert_eq!(
            orig_cmd
                .args
                .iter()
                .filter(|a| a.starts_with("-javaagent:") && a.contains("byte-buddy-agent"))
                .count(),
            1
        );
        assert!(!orig_cmd
            .args
            .iter()
            .any(|a| a == "-Drewind.autoByteBuddyAgent=true"));

        let full_command: Vec<String> = std::iter::once(orig_cmd.program.clone())
            .chain(orig_cmd.args.clone())
            .collect();
        let rec = RunRecord {
            format_version: 1,
            run_id: "jvm_bb_user_01".to_string(),
            runtime: RuntimeKind::Jvm,
            runtime_version: "21.0.5".to_string(),
            target: resolved.target,
            command: full_command,
            inputs_hash: resolved.inputs_hash.clone(),
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: check_args.max_steps,
            timeout_virtual_ns: 30_000_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status: RunStatus::Pass,
            exit_code: 0,
            steps: 1,
            virtual_time_ns: 0,
            event_count: 1,
            event_hash: "sha256:00".to_string(),
            failure: None,
            started_at_utc: "2026-12-10T00:00:00Z".to_string(),
            duration_ms: 1,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".to_string(),
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
            replayable: Some(true),
            unmanaged_threads_observed: None,
            unmanaged_thread_names: None,
            target_reached: None,
            target_name: None,
            target_entry: None,
            assertion_entry: None,
            causal_boundary_reached: None,
            valid_completion: None,
            first_blocker: None,
            fault_telemetry: None,
            perturbation_induced: None,
            perturbation_kind: None,
            signature_matched: None,
            matched_signature: None,
            perturbations: resolved.perturbations,
        };

        let plain = JvmBackend {
            extra: JvmCliExtra::default(),
        };
        let replay = plain
            .resolve_for_existing_detailed_in(&rec, &root_canon)
            .unwrap();
        assert_eq!(
            replay.inputs_hash.as_deref(),
            Some(resolved.inputs_hash.as_str())
        );

        let mut req17 = req;
        req17.runtime_version = "17.0.5".to_string();
        let replay_cmd = replay
            .adapter
            .build_command(&req17, &run_dir, &run_dir.join(".worker_config.json"))
            .unwrap();
        assert!(
            replay_cmd.args.contains(&user_bb_no_opts),
            "replay must keep explicit user Byte Buddy agent even on JDK 17: {:?}",
            replay_cmd.args
        );
    }
}
