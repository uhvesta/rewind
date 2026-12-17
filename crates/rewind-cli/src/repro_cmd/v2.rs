//! `rewind repro` input preparation for every capsule format (F-TRUST-04).
//!
//! `rewind-capsule/v1` capsules go straight to the 6-stage pipeline; `rewind-bazel-capsule/v1`
//! capsules are replayed through the local Bazel (`super::bazel`, F-TRUST-05). A binary
//! `capsule-v2.bin` from `rewind repro import` is only a failure anchor (target id,
//! exception, message, frames): it records no launch inputs. For a JVM test target whose
//! launch resolves locally (`--cp`, or the same Gradle/Maven/heuristic resolution
//! `rewind check` uses under `--dir`, plus the local JDK) it is converted into a local
//! `CapsuleV1` that then flows through the common pipeline. Nothing recorded in the capsule is
//! executed: only its target string (validated) and its failure text are used. Anything else
//! yields a diagnosis-only `rewind-repro/v1` report naming what is missing.

use super::ReproArgs;
use crate::pointers::shell_quote_arg;
use anyhow::{bail, Context, Result};
use rewind_core::capsule::{
    hash_classpath_entry, load_capsule_file, normalize_os_name, CapsuleClasspathEntry,
    CapsuleExceptionEntry, CapsuleFailure, CapsuleHostInfo, CapsuleTestLaunch, CapsuleTestRun,
    CapsuleV1, LoadedCapsule, SyncSketchEvent, SyncSketchEventKind, SyncSketchV1,
    CAPSULE_SCHEMA_VERSION, SYNC_SKETCH_SCHEMA_VERSION,
};
use rewind_core::capsule_v2::{CapsuleV2, SyncOpKind, SyncRingEntry};
use rewind_core::prove::{prove_auto, CausalProof, FactorIntervention, ProofVerdict, ProveConfig};
use rewind_core::repro::{
    extract_expected_signature_from_capsule, CulpritRange, FlakeKind, GuidedCheckOutcome,
    OrderProbeResult, OrderProbeRun, ReproReport, ReproStageRecord, ReproVerdict,
    UninstrumentedRunResult, UninstrumentedTestFailure, VictimOutcome, REPRO_SCHEMA_VERSION,
};
use rewind_core::runner::{
    execute_check_batch, wall_timeout_ms_from_env, ChildKillGuard, RunMode, RunRequest,
    WaitOutcome,
};
use rewind_core::schema::{
    ExpectedSignature, PerturbationConfig, RuntimeKind, StrategyKind, DEFAULT_LOCALE,
    DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
};
use rewind_core::store::{resolve_store_with_workdir, RunStore};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Anchor target id `import-failure` writes when the log names no test.
const SYNTHETIC_TARGET: &str = "unknown_target";
/// `profileTier` of a `CapsuleV1` synthesized from an imported anchor.
pub const IMPORTED_PROFILE_TIER: &str = "imported";
const IMPORTED_TASK_PATH: &str = ":imported";

/// Explicit allowlist of safe JVM system properties accepted from `CapsuleV2` Slab 4.
/// Matches `rewind_core::capsule::trust` and never admits code-loading, security, SSL,
/// native-library, or `rewind.*` control-plane properties.
const ALLOWED_JVM_V2_SYS_PROPS: &[&str] = &[
    "user.timezone",
    "user.language",
    "user.country",
    "user.variant",
    "file.encoding",
    "sun.jnu.encoding",
    "java.util.concurrent.ForkJoinPool.common.parallelism",
    "java.awt.headless",
    "java.net.preferIPv4Stack",
    "java.net.preferIPv6Addresses",
];

/// Explicit allowlist of safe environment variables accepted from `CapsuleV2` Slab 4.
const ALLOWED_JVM_V2_ENV_VARS: &[&str] = &[
    "TZ",
    "LC_ALL",
    "LANG",
    "LC_CTYPE",
    "LC_TIME",
    "LC_NUMERIC",
    "SALT32L",
    "REWIND_SALT32L",
];

/// Priority synchronization / entropy site resolved from Slab 1/2 + Slab 6 (`SiteInternTable`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedSiteAnchor {
    pub site_id: u32,
    pub symbol: String,
    pub op_count: usize,
    pub thread_count: usize,
}

/// Safe, allowlisted JVM repro context extracted from `CapsuleV2` Slabs 1–4 + Slab 6.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct JvmCapsuleV2Context {
    pub timezone: Option<String>,
    pub locale: Option<String>,
    pub virtual_clock_epoch_ns: Option<i64>,
    pub salt32l: Option<i64>,
    pub master_entropy_seed: Option<u64>,
    pub allowlisted_sys_props: BTreeMap<String, String>,
    pub allowlisted_env_vars: BTreeMap<String, String>,
    pub resolved_site_anchors: Vec<ResolvedSiteAnchor>,
    pub wire_frame_count: usize,
    pub sync_event_count: usize,
}

fn is_safe_v2_prop_value(raw: &str) -> bool {
    let v = raw.trim();
    if v.is_empty() || v.len() > 128 {
        return false;
    }
    if v.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    if v.starts_with("[REDACTED")
        || v.contains("[REDACTED")
        || v.starts_with("sha256:")
    {
        return false;
    }
    true
}

/// Parse a BCP-47 (`tr-TR`, `en-US`, `zh-Hans-CN`) or POSIX (`en_US.UTF-8`, `tr_TR@euro`) locale
/// tag into `(user.language, Option<user.country>)`.
fn parse_locale_parts(raw: &str) -> Option<(String, Option<String>)> {
    let trimmed = raw.trim();
    if !is_safe_v2_prop_value(trimmed) {
        return None;
    }
    let base = trimmed.split(['.', '@']).next().unwrap_or("").trim();
    if base.is_empty()
        || base.eq_ignore_ascii_case("C")
        || base.eq_ignore_ascii_case("POSIX")
    {
        return None;
    }
    let mut parts = base.split(['-', '_']).filter(|s| !s.is_empty());
    let lang = parts.next()?;
    if !(2..=8).contains(&lang.len()) || !lang.chars().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    let is_region = |seg: &str| {
        (seg.len() == 2 && seg.chars().all(|c| c.is_ascii_alphabetic()))
            || (seg.len() == 3 && seg.chars().all(|c| c.is_ascii_digit()))
    };
    let country = match parts.next() {
        Some(seg) if is_region(seg) => Some(seg.to_ascii_uppercase()),
        Some(seg) if seg.len() == 4 && seg.chars().all(|c| c.is_ascii_alphabetic()) => parts
            .next()
            .filter(|next_seg| is_region(next_seg))
            .map(|next_seg| next_seg.to_ascii_uppercase()),
        _ => None,
    };
    Some((lang.to_ascii_lowercase(), country))
}

/// Extract safe, allowlisted JVM repro context from `CapsuleV2` Slabs 1–4 + Slab 6 (`SiteInternTable`).
pub fn extract_jvm_v2_repro_context(cap: &CapsuleV2) -> JvmCapsuleV2Context {
    let mut site_stats: BTreeMap<u32, (String, usize, BTreeSet<u64>)> = BTreeMap::new();
    for entry in &cap.sync_ring {
        if let Some(sym) = cap
            .resolve_site(entry.site_id)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let rec = site_stats
                .entry(entry.site_id)
                .or_insert_with(|| (sym.to_string(), 0, BTreeSet::new()));
            rec.1 += 1;
            rec.2.insert(entry.thread_id);
        }
    }
    for entry in &cap.clock_rng_entries {
        if let Some(sym) = cap
            .resolve_site(entry.site_id)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let rec = site_stats
                .entry(entry.site_id)
                .or_insert_with(|| (sym.to_string(), 0, BTreeSet::new()));
            rec.1 += 1;
            rec.2.insert(entry.thread_id);
        }
    }
    for (&site_id, raw_sym) in &cap.site_table {
        let sym = raw_sym.trim();
        if !sym.is_empty() {
            site_stats
                .entry(site_id)
                .or_insert_with(|| (sym.to_string(), 0, BTreeSet::new()));
        }
    }

    let mut resolved_site_anchors: Vec<ResolvedSiteAnchor> = site_stats
        .into_iter()
        .map(|(site_id, (symbol, op_count, threads))| ResolvedSiteAnchor {
            site_id,
            symbol,
            op_count,
            thread_count: threads.len(),
        })
        .collect();
    resolved_site_anchors.sort_by(|a, b| {
        (b.thread_count > 1)
            .cmp(&(a.thread_count > 1))
            .then_with(|| b.thread_count.cmp(&a.thread_count))
            .then_with(|| b.op_count.cmp(&a.op_count))
            .then_with(|| a.site_id.cmp(&b.site_id))
    });

    let timezone = Some(cap.entropy_header.timezone.trim())
        .filter(|v| is_safe_v2_prop_value(v))
        .map(str::to_string);
    let locale = Some(cap.entropy_header.locale.trim())
        .filter(|v| is_safe_v2_prop_value(v))
        .map(str::to_string);
    let virtual_clock_epoch_ns = (cap.entropy_header.virtual_clock_epoch_ns != 0)
        .then_some(cap.entropy_header.virtual_clock_epoch_ns);
    let salt32l = cap.entropy_header.salt32l;
    let master_entropy_seed = (cap.entropy_header.master_entropy_seed != 0)
        .then_some(cap.entropy_header.master_entropy_seed);

    let mut allowlisted_sys_props = BTreeMap::new();
    for (k, v) in &cap.env_file_table.sys_props {
        let key = k.trim();
        if ALLOWED_JVM_V2_SYS_PROPS.contains(&key) && is_safe_v2_prop_value(v) {
            allowlisted_sys_props.insert(key.to_string(), v.trim().to_string());
        }
    }

    let mut allowlisted_env_vars = BTreeMap::new();
    for (k, v) in &cap.env_file_table.env_vars {
        let key = k.trim();
        if ALLOWED_JVM_V2_ENV_VARS.contains(&key) && is_safe_v2_prop_value(v) {
            allowlisted_env_vars.insert(key.to_string(), v.trim().to_string());
        }
    }

    if let Some(ref tz) = timezone {
        allowlisted_sys_props
            .entry("user.timezone".to_string())
            .or_insert_with(|| tz.clone());
        allowlisted_env_vars
            .entry("TZ".to_string())
            .or_insert_with(|| tz.clone());
    }
    if let Some(ref loc) = locale {
        if let Some((lang, country)) = parse_locale_parts(loc) {
            allowlisted_sys_props
                .entry("user.language".to_string())
                .or_insert(lang);
            if let Some(country) = country {
                allowlisted_sys_props
                    .entry("user.country".to_string())
                    .or_insert(country);
            }
        }
        allowlisted_env_vars
            .entry("LANG".to_string())
            .or_insert_with(|| loc.clone());
    }
    if let Some(salt) = salt32l {
        allowlisted_env_vars
            .entry("REWIND_SALT32L".to_string())
            .or_insert_with(|| salt.to_string());
    }

    JvmCapsuleV2Context {
        timezone,
        locale,
        virtual_clock_epoch_ns,
        salt32l,
        master_entropy_seed,
        allowlisted_sys_props,
        allowlisted_env_vars,
        resolved_site_anchors,
        wire_frame_count: cap.wire_frames.len(),
        sync_event_count: cap.sync_ring.len(),
    }
}

/// Synthesize a Tier-2 `SyncSketchV1` from `CapsuleV2` Slab 1 (`sync_ring`) + Slab 6 (`site_table`).
pub fn synthesize_sync_sketch_from_v2(cap: &CapsuleV2, target: &str) -> Option<SyncSketchV1> {
    if cap.sync_ring.is_empty() {
        return None;
    }
    let mut ordered: Vec<&SyncRingEntry> = cap.sync_ring.iter().collect();
    ordered.sort_by_key(|e| (e.lamport_clock, e.thread_id));

    let events: Vec<SyncSketchEvent> = ordered
        .into_iter()
        .enumerate()
        .map(|(idx, entry)| {
            let kind = match entry.op_kind {
                SyncOpKind::Lock
                | SyncOpKind::Park
                | SyncOpKind::VolatileRead
                | SyncOpKind::AtomicRmw
                | SyncOpKind::Await => SyncSketchEventKind::LockAcquire,
                SyncOpKind::Unlock | SyncOpKind::Unpark | SyncOpKind::VolatileWrite => {
                    SyncSketchEventKind::LockRelease
                }
                SyncOpKind::TaskSubmit => SyncSketchEventKind::ExecutorEnqueue,
                SyncOpKind::TaskRun => SyncSketchEventKind::ExecutorDequeue,
            };
            let loc = cap
                .resolve_site(entry.site_id)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            SyncSketchEvent {
                seq: (idx + 1) as u64,
                logical_clock: entry.lamport_clock,
                tid: format!("T{}", entry.thread_id),
                kind,
                resource: Some(format!("res:0x{:016x}", entry.resource_id)),
                loc,
                peer_tid: None,
                task_id: None,
                detail: Some(format!("siteId={} op={:?}", entry.site_id, entry.op_kind)),
            }
        })
        .collect();

    let count = events.len() as u64;
    Some(SyncSketchV1 {
        schema_version: SYNC_SKETCH_SCHEMA_VERSION.to_string(),
        target: Some(target.to_string()),
        failure_seq: Some(count),
        window_size: Some(count),
        dropped_events: 0,
        events,
        edges: Vec::new(),
    })
}

/// Build safe, parseable `rewind check` CLI flags for JVM Slab 2 entropy (seed, timezone, locale).
pub fn build_jvm_v2_check_args(ctx: &JvmCapsuleV2Context) -> Vec<String> {
    let mut flags = Vec::new();
    if let Some(seed) = ctx.master_entropy_seed {
        flags.push("--seed".to_string());
        flags.push(seed.to_string());
    }
    if let Some(tz) = ctx
        .timezone
        .as_deref()
        .or_else(|| ctx.allowlisted_sys_props.get("user.timezone").map(String::as_str))
    {
        flags.push("--jvm-arg".to_string());
        flags.push(format!("-Duser.timezone={tz}"));
    }
    let locale_parts = ctx
        .locale
        .as_deref()
        .and_then(parse_locale_parts)
        .or_else(|| {
            ctx.allowlisted_sys_props.get("user.language").map(|lang| {
                (
                    lang.clone(),
                    ctx.allowlisted_sys_props.get("user.country").cloned(),
                )
            })
        });
    if let Some((lang, country)) = locale_parts {
        flags.push("--jvm-arg".to_string());
        flags.push(format!("-Duser.language={lang}"));
        if let Some(country) = country {
            flags.push("--jvm-arg".to_string());
            flags.push(format!("-Duser.country={country}"));
        }
    }
    flags
}

fn format_v2_slab_summary(ctx: &JvmCapsuleV2Context) -> String {
    let mut parts = Vec::new();
    parts.push(format!("syncEvents={}", ctx.sync_event_count));
    if ctx.resolved_site_anchors.is_empty() {
        parts.push("siteAnchors=0".to_string());
    } else {
        let preview = ctx
            .resolved_site_anchors
            .iter()
            .take(3)
            .map(|a| a.symbol.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        parts.push(format!(
            "siteAnchors={} [{preview}]",
            ctx.resolved_site_anchors.len()
        ));
    }
    parts.push(format!("wireFrames={}", ctx.wire_frame_count));
    if let Some(ref tz) = ctx.timezone {
        parts.push(format!("tz={tz}"));
    }
    if let Some(ref loc) = ctx.locale {
        parts.push(format!("locale={loc}"));
    }
    if let Some(seed) = ctx.master_entropy_seed {
        parts.push(format!("seed={seed}"));
    }
    if let Some(epoch_ns) = ctx.virtual_clock_epoch_ns {
        parts.push(format!("clockEpochNs={epoch_ns}"));
    }
    if let Some(salt) = ctx.salt32l {
        parts.push(format!("salt32l={salt}"));
    }
    parts.join(", ")
}

fn safe_capsule_stem(capsule_path: &Path) -> Option<String> {
    let stem = capsule_path.file_stem()?.to_string_lossy().into_owned();
    if stem.is_empty() || stem == "." || stem == ".." || stem.contains(['/', '\\']) {
        return None;
    }
    Some(stem)
}

/// What `handle_repro` should do with the capsule at `CAPSULE_PATH`.
#[derive(Debug)]
pub enum PreparedCapsule {
    /// Run the common 6-stage pipeline on this capsule.
    Run(Box<CapsuleV1>),
    /// Imported anchor whose launch cannot be built locally: emit this report and stop.
    DiagnosisOnly(Box<ReproReport>),
    /// `rewind-bazel-capsule/v1`: replay through the local Bazel (`super::bazel`).
    BazelReplay(Box<rewind_core::bazel_wrap::BazelCapsuleV1>),
    /// Imported Python/pytest `capsule-v2.bin` resolved against the local Python project.
    PythonReplay(Box<PythonReproPlan>),
}

/// Launch inputs resolved on this machine for an imported Python/pytest `capsule-v2.bin`.
#[derive(Debug)]
pub struct PythonReproPlan {
    pub capsule: CapsuleV2,
    pub target: String,
    pub work_dir: PathBuf,
    pub python_exe: PathBuf,
    pub venv_dir: Option<PathBuf>,
    pub python_version: String,
    pub has_rewindpy: bool,
    pub pythonpath_entries: Vec<PathBuf>,
    pub worker_prefix_tests: Vec<String>,
    pub capsule_signature: Option<ExpectedSignature>,
}

/// Launch inputs resolved on this machine for an imported JVM target.
#[derive(Clone, Debug)]
pub struct LocalJvmLaunch {
    pub java_exe: PathBuf,
    pub classpath: Vec<PathBuf>,
    pub jvm_args: Vec<String>,
    pub work_dir: PathBuf,
}

type LaunchResolver<'a> = &'a dyn Fn(&ReproArgs, &str) -> Result<LocalJvmLaunch>;

/// Load `capsule_path` in any supported format and decide how `rewind repro` proceeds.
pub fn prepare_repro_capsule(args: &ReproArgs, capsule_path: &Path) -> Result<PreparedCapsule> {
    prepare_with_resolver(args, capsule_path, &resolve_local_jvm_launch)
}

/// Same classpath resolution `rewind check` uses (`--cp`/`CLASSPATH`, else the Gradle test-task
/// probe, Maven, or build-dir heuristics), rooted at `--dir`, plus the local JDK. The Gradle
/// probe's JVM args and task path are not exposed by this API, so none are carried over.
fn resolve_local_jvm_launch(args: &ReproArgs, _target: &str) -> Result<LocalJvmLaunch> {
    use rewindjvm_cli::agent::{
        find_agent_jar, find_java_executable, resolve_classpath_with_gradle_task,
    };
    let agent_jar = find_agent_jar(args.agent_jar.as_deref(), &args.dir)?;
    let (classpath, _) =
        resolve_classpath_with_gradle_task(args.cp.as_deref(), &agent_jar, &args.dir, None);
    Ok(LocalJvmLaunch {
        java_exe: find_java_executable()?,
        classpath,
        jvm_args: Vec::new(),
        work_dir: args.dir.clone(),
    })
}

/// Host fields the imported anchor recorded (from its sys-prop / env table), if any.
fn recorded_prop(cap: &CapsuleV2, keys: &[&str]) -> Option<String> {
    let table = &cap.env_file_table;
    keys.iter().find_map(|k| {
        table
            .sys_props
            .get(*k)
            .or_else(|| table.env_vars.get(*k))
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    })
}

fn prepare_with_resolver(
    args: &ReproArgs,
    capsule_path: &Path,
    resolver: LaunchResolver<'_>,
) -> Result<PreparedCapsule> {
    let loaded = load_capsule_file(capsule_path)?;
    if !matches!(loaded, LoadedCapsule::V2(_)) && args.target.is_some() {
        bail!(
            "--target applies only to an imported capsule-v2 anchor; {} is {} and records its own failing test",
            capsule_path.display(),
            loaded.format_name()
        );
    }
    match loaded {
        LoadedCapsule::V1(capsule) => Ok(PreparedCapsule::Run(Box::new(capsule))),
        // Never through the `CapsuleV1` adapter: it has no launch and fabricates a JVM target.
        LoadedCapsule::Bazel(cap) => Ok(PreparedCapsule::BazelReplay(Box::new(cap))),
        LoadedCapsule::V2(cap) => prepare_v2(args, capsule_path, &cap, resolver),
    }
}

/// Reject strings that could be mistaken for a flag or smuggle control characters.
pub fn validate_target(target: &str) -> Result<()> {
    if target.trim().is_empty() {
        bail!("test target is empty");
    }
    if target.starts_with('-') {
        bail!("test target '{target}' must not start with '-'");
    }
    if target.chars().any(char::is_control) {
        bail!("test target {target:?} contains control characters");
    }
    if target.len() > 8192 {
        bail!("test target is longer than 8192 bytes");
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TargetKind {
    Jvm,
    Python,
    Other,
}

fn is_java_qualified_name(s: &str) -> bool {
    !s.is_empty()
        && s.split('.').all(|seg| {
            let mut chars = seg.chars();
            chars
                .next()
                .is_some_and(|c| c.is_alphabetic() || c == '_' || c == '$')
                && chars.all(|c| c.is_alphanumeric() || c == '_' || c == '$')
        })
}

fn classify_target(target: &str) -> TargetKind {
    if target.contains("::") || target.ends_with(".py") {
        return TargetKind::Python;
    }
    let (class, method) = match target.split_once('#') {
        Some((c, m)) => (c, Some(m)),
        None => (target, None),
    };
    let method_ok = method.is_none_or(|m| !m.is_empty() && !m.contains(char::is_whitespace));
    if class.contains('.') && is_java_qualified_name(class) && method_ok {
        TargetKind::Jvm
    } else {
        TargetKind::Other
    }
}

/// pytest node id (`tests/test_x.py::test_y`).
pub(crate) fn is_pytest_target(target: &str) -> bool {
    classify_target(target) == TargetKind::Python
}

/// JVM test id (`pkg.Class` or `pkg.Class#method`) that `rewind repro` can launch.
pub(crate) fn is_jvm_test_target(target: &str) -> bool {
    classify_target(target) == TargetKind::Jvm
}

/// `pkg.Class` or `pkg.Class#method` -> (`pkg.Class`, `method` or empty).
fn split_jvm_target(target: &str) -> (&str, &str) {
    target.split_once('#').unwrap_or((target, ""))
}

/// Is the target class present in a resolved classpath directory? Jars are not opened:
/// when only jars could hold it the answer is "unverified", which is accepted.
fn class_on_classpath(class: &str, classpath: &[PathBuf]) -> bool {
    let rel = format!("{}.class", class.replace('.', "/"));
    classpath.iter().any(|entry| {
        entry.join(&rel).is_file()
            || (entry.is_file()
                && entry
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("jar")))
    })
}

/// Build the `CapsuleV1` the common pipeline runs for an imported anchor. With `launch == None`
/// the capsule carries only the failure (used to derive the expected signature).
pub fn synthesize_capsule_v1(
    cap: &CapsuleV2,
    target: &str,
    launch: Option<&LocalJvmLaunch>,
    created_at: String,
) -> CapsuleV1 {
    let anchor = &cap.failure_anchor;
    let (class, method) = split_jvm_target(target);
    let exception_type = Some(anchor.exception_class.trim().to_string()).filter(|s| !s.is_empty());
    let message = Some(anchor.message.trim().to_string()).filter(|s| !s.is_empty());
    let failure_message = match (&exception_type, &message) {
        (Some(t), Some(m)) => Some(format!("{t}: {m}")),
        (Some(t), None) => Some(t.clone()),
        (None, m) => m.clone(),
    };
    let exception_chain = if exception_type.is_some() || message.is_some() {
        vec![CapsuleExceptionEntry {
            r#type: exception_type,
            message: message.clone(),
        }]
    } else {
        Vec::new()
    };
    let task_path = launch
        .and_then(|l| {
            l.jvm_args
                .iter()
                .find_map(|a| a.strip_prefix("-Drewind.gradleTask="))
        })
        .unwrap_or(IMPORTED_TASK_PATH)
        .to_string();

    let v2_ctx = extract_jvm_v2_repro_context(cap);
    let test_launches = launch
        .map(|l| {
            let jdk_home = l
                .java_exe
                .canonicalize()
                .ok()
                .and_then(|p| p.parent()?.parent().map(Path::to_path_buf))
                .filter(|home| home.join("bin").join("java").is_file());
            vec![CapsuleTestLaunch {
                task_path: task_path.clone(),
                jdk_version: None,
                jdk_home: jdk_home.map(|h| h.to_string_lossy().into_owned()),
                executable: Some(l.java_exe.to_string_lossy().into_owned()),
                // `-Drewind.*` (e.g. the locally generated `-Drewind.gradleTask=`) is rewind's own
                // control plane: the executor sets what it needs, and the trust policy refuses it.
                jvm_args: l
                    .jvm_args
                    .iter()
                    .filter(|a| !a.starts_with("-Drewind."))
                    .cloned()
                    .collect(),
                classpath: l
                    .classpath
                    .iter()
                    .map(|p| CapsuleClasspathEntry {
                        path: p.to_string_lossy().into_owned(),
                        kind: Some((if p.is_dir() { "directory" } else { "file" }).to_string()),
                        sha256: hash_classpath_entry(p).ok().flatten(),
                        size_bytes: None,
                    })
                    .collect(),
                system_properties: v2_ctx.allowlisted_sys_props.clone(),
                env_vars: v2_ctx.allowlisted_env_vars.clone(),
                working_dir: Some(l.work_dir.to_string_lossy().into_owned()),
                max_parallel_forks: Some(1),
                fork_every: None,
            }]
        })
        .unwrap_or_default();

    CapsuleV1 {
        schema_version: CAPSULE_SCHEMA_VERSION.to_string(),
        created_at,
        profile_tier: Some(IMPORTED_PROFILE_TIER.to_string()),
        requested_tasks: Vec::new(),
        build_outcome: Some("FAILED".to_string()),
        host: CapsuleHostInfo {
            os: recorded_prop(cap, &["os.name", "sys.platform"]).unwrap_or_default(),
            os_version: recorded_prop(cap, &["os.version"]),
            arch: recorded_prop(cap, &["os.arch"]),
            available_processors: recorded_prop(
                cap,
                &["rewind.availableProcessors", "availableProcessors", "NUMBER_OF_PROCESSORS"],
            )
            .and_then(|v| v.parse().ok()),
            jvm_version: recorded_prop(
                cap,
                &["java.version", "java.runtime.version", "python.version"],
            ),
            host_load_average: None,
        },
        git: None,
        tasks: Vec::new(),
        test_launches,
        test_runs: vec![CapsuleTestRun {
            order: 0,
            task_path: task_path.clone(),
            class_name: Some(class.to_string()),
            method_name: method.to_string(),
            display_name: target.to_string(),
            outcome: "FAILED".to_string(),
            start_ms: 0,
            duration_ms: 0,
            fork: None,
            failure_message: failure_message.clone(),
            failure_stack: anchor.stack_frames.clone(),
            exception_chain: exception_chain.clone(),
        }],
        failures: vec![CapsuleFailure {
            kind: "test_failure".to_string(),
            task_path,
            class_name: Some(class.to_string()),
            method_name: Some(method.to_string()).filter(|m| !m.is_empty()),
            fork: None,
            summary: failure_message,
            exception_chain,
        }],
        tier1_events_path: None,
        tier2_sketch_path: None,
        truncation: None,
    }
}

fn now_utc() -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    rewind_core::bisect_time::format_epoch_utc(ms)
}

fn prepare_v2(
    args: &ReproArgs,
    capsule_path: &Path,
    cap: &CapsuleV2,
    resolver: LaunchResolver<'_>,
) -> Result<PreparedCapsule> {
    let anchor = &cap.failure_anchor;
    if let Some(explicit) = args.target.as_deref() {
        validate_target(explicit)?;
    }
    let anchor_target = anchor.target_id.trim();
    let anchor_usable = !anchor_target.is_empty()
        && anchor_target != SYNTHETIC_TARGET
        && validate_target(anchor_target).is_ok();
    let target = args
        .target
        .as_deref()
        .map(str::trim)
        .map(str::to_string)
        .or_else(|| anchor_usable.then(|| anchor_target.to_string()));

    let v2_ctx = extract_jvm_v2_repro_context(cap);
    let slab_summary = format_v2_slab_summary(&v2_ctx);

    let mut stages = vec![ReproStageRecord {
        stage: 0,
        name: "capsule_decode".to_string(),
        status: "ok".to_string(),
        detail: format!(
            "rewind-capsule-v2 (RWCAP002) imported failure anchor: target={}, exception={}, stackFrames={}, workerPrefixTests={} (not replayed); slabs: {slab_summary}; the capsule records no launch inputs",
            if anchor_usable { anchor_target } else { "not recorded" },
            if anchor.exception_class.is_empty() { "not recorded" } else { anchor.exception_class.as_str() },
            anchor.stack_frames.len(),
            cap.env_file_table.worker_prefix_tests.len()
        ),
    }];

    let missing = match target.as_deref() {
        None => Missing::Target,
        Some(t) => match classify_target(t) {
            TargetKind::Python => {
                let file_part = rewindpy_cli::project::split_nodeid_outside_brackets(t)
                    .into_iter()
                    .next()
                    .unwrap_or("")
                    .trim();
                let file_rel = Path::new(file_part);
                let safe_rel = !file_part.is_empty()
                    && !file_rel.is_absolute()
                    && !file_rel
                        .components()
                        .any(|c| matches!(c, std::path::Component::ParentDir));
                if !safe_rel {
                    Missing::PythonLaunch(format!(
                        "target path '{file_part}' must be a relative path inside '{}'",
                        args.dir.display()
                    ))
                } else {
                    match rewindpy_cli::project::discover_project_in(&args.dir, None, None, Some(t)) {
                        Err(e) => Missing::PythonLaunch(format!("{e:#}")),
                        Ok(proj) => {
                            let work_dir = if proj.project_root.join(file_rel).exists() {
                                Some(proj.project_root.clone())
                            } else if args.dir.join(file_rel).exists() {
                                Some(args.dir.clone())
                            } else {
                                None
                            };
                            if let Some(work_dir) = work_dir {
                                let capsule_signature = extract_expected_signature_from_capsule(
                                    &synthesize_capsule_v1(cap, t, None, String::new()),
                                );
                                return Ok(PreparedCapsule::PythonReplay(Box::new(
                                    PythonReproPlan {
                                        capsule: cap.clone(),
                                        target: t.to_string(),
                                        work_dir,
                                        python_exe: proj.python_exe,
                                        venv_dir: proj.venv_dir,
                                        python_version: proj.python_version,
                                        has_rewindpy: proj.has_rewindpy,
                                        pythonpath_entries: proj.pythonpath_entries,
                                        worker_prefix_tests: cap
                                            .env_file_table
                                            .worker_prefix_tests
                                            .clone(),
                                        capsule_signature,
                                    },
                                )));
                            }
                            Missing::PythonLaunch(format!(
                                "test file '{file_part}' not found under '{}' or '{}'",
                                proj.project_root.display(),
                                args.dir.display()
                            ))
                        }
                    }
                }
            }
            TargetKind::Other => Missing::NotJvmTest,
            TargetKind::Jvm => match resolver(args, t) {
                Err(e) => Missing::Launch(format!("{e:#}")),
                Ok(launch) => {
                    let (class, _) = split_jvm_target(t);
                    if launch.classpath.is_empty() || !class_on_classpath(class, &launch.classpath)
                    {
                        Missing::Launch(format!(
                            "class {class} is not in the {} classpath entr(y/ies) resolved under '{}' (compile the tests first, or pass --cp)",
                            launch.classpath.len(),
                            args.dir.display()
                        ))
                    } else {
                        let mut capsule = synthesize_capsule_v1(cap, t, Some(&launch), now_utc());
                        let sketch_path =
                            synthesize_sync_sketch_from_v2(cap, t).and_then(|sketch| {
                                let stem = safe_capsule_stem(capsule_path)?;
                                let imported_dir = resolve_store_with_workdir(
                                    args.store.as_deref(),
                                    Some(&args.dir),
                                )
                                .join("imported");
                                std::fs::create_dir_all(&imported_dir).ok()?;
                                let path = imported_dir.join(format!("{stem}.sync-sketch.json"));
                                let json = serde_json::to_string_pretty(&sketch).ok()?;
                                std::fs::write(&path, format!("{json}\n")).ok()?;
                                Some(path)
                            });
                        if let Some(ref p) = sketch_path {
                            capsule.tier2_sketch_path = Some(p.to_string_lossy().into_owned());
                        }
                        let sketch_note = sketch_path
                            .as_ref()
                            .map(|p| format!(", syncSketch={}", p.display()))
                            .unwrap_or_default();
                        eprintln!(
                            "repro: imported capsule-v2 anchor -> local launch for {t} (java={}, {} classpath entries, workDir={}, {slab_summary}{sketch_note}); only validated anchor metadata and allowlisted env/entropy properties come from the capsule",
                            launch.java_exe.display(),
                            launch.classpath.len(),
                            launch.work_dir.display()
                        );
                        return Ok(PreparedCapsule::Run(Box::new(capsule)));
                    }
                }
            },
        },
    };

    let signature = extract_expected_signature_from_capsule(&synthesize_capsule_v1(
        cap,
        target.as_deref().unwrap_or(""),
        None,
        String::new(),
    ));
    let sig_path = signature.as_ref().and_then(|sig| {
        let stem = safe_capsule_stem(capsule_path)?;
        let imported_dir =
            resolve_store_with_workdir(args.store.as_deref(), Some(&args.dir)).join("imported");
        std::fs::create_dir_all(&imported_dir).ok()?;
        let path = imported_dir.join(format!("{stem}.expected-signature.json"));
        let json = serde_json::to_string_pretty(sig).ok()?;
        std::fs::write(&path, format!("{json}\n")).ok()?;
        Some(path)
    });

    let reason = missing.reason(target.as_deref());
    stages.push(ReproStageRecord {
        stage: 1,
        name: "launch_resolve".to_string(),
        status: "missing".to_string(),
        detail: reason.trim_start_matches("diagnosis_only: ").to_string(),
    });
    if let Some(ref p) = sig_path {
        stages.push(ReproStageRecord {
            stage: 2,
            name: "signature_export".to_string(),
            status: "ok".to_string(),
            detail: format!("wrote the anchor's expected signature to {}", p.display()),
        });
    }

    let next = diagnosis_next(
        capsule_path,
        &args.dir,
        target.as_deref(),
        &missing,
        sig_path.as_deref(),
        Some(&v2_ctx),
    );
    Ok(PreparedCapsule::DiagnosisOnly(Box::new(ReproReport {
        schema_version: REPRO_SCHEMA_VERSION.to_string(),
        verdict: ReproVerdict::Inconclusive { reason },
        target: target.unwrap_or_else(|| "<not recorded>".to_string()),
        capsule_path: capsule_path.to_path_buf(),
        env_mismatches: Vec::new(),
        signatures: Vec::new(),
        launch_plan: None,
        stages,
        uninstrumented_runs: Vec::new(),
        order_probe: None,
        guided_outcome: None,
        proof: None,
        failing_run_id: None,
        culprit_ranges: Vec::new(),
        next_commands: next,
        expected_signature: signature,
        signature_matched_runs: 0,
        unmatched_failures: 0,
    })))
}

enum Missing {
    Target,
    PythonLaunch(String),
    NotJvmTest,
    Launch(String),
}

impl Missing {
    fn reason(&self, target: Option<&str>) -> String {
        let t = target.unwrap_or("");
        match self {
            Missing::Target => "diagnosis_only: missing target: the imported log names no test (anchor target not recorded); pass --target <pkg.Class#method> (JVM) or --target <tests/test_x.py::test_y> (pytest)".to_string(),
            Missing::PythonLaunch(why) => format!(
                "diagnosis_only: missing python launch: no local Python/pytest launch could be resolved for '{t}': {why}"
            ),
            Missing::NotJvmTest => format!(
                "diagnosis_only: missing target: '{t}' is not a JVM test id (pkg.Class or pkg.Class#method) or pytest node id (tests/test_x.py::test_y); pass --target <pkg.Class#method> or --target <tests/test_x.py::test_y>"
            ),
            Missing::Launch(why) => format!(
                "diagnosis_only: missing classpath: no local JVM launch could be resolved for '{t}': {why}"
            ),
        }
    }
}

fn cd_prefix_for_dir(dir: &Path) -> String {
    if dir == Path::new(".") {
        String::new()
    } else {
        format!("cd {} && ", shell_quote_arg(&dir.to_string_lossy()))
    }
}

fn path_for_cd(dir: &Path, path: &Path) -> String {
    if dir == Path::new(".") || path.is_absolute() {
        shell_quote_arg(&path.to_string_lossy())
    } else if let Ok(rel) = path.strip_prefix(dir) {
        shell_quote_arg(&rel.to_string_lossy())
    } else if let Ok(cwd) = std::env::current_dir() {
        shell_quote_arg(&cwd.join(path).to_string_lossy())
    } else {
        shell_quote_arg(&path.to_string_lossy())
    }
}

fn diagnosis_next(
    capsule_path: &Path,
    dir: &Path,
    target: Option<&str>,
    missing: &Missing,
    sig_path: Option<&Path>,
    v2_ctx: Option<&JvmCapsuleV2Context>,
) -> Vec<String> {
    let cap = shell_quote_arg(&capsule_path.to_string_lossy());
    let dir_flag = if dir == Path::new(".") {
        String::new()
    } else {
        format!(" --dir {}", shell_quote_arg(&dir.to_string_lossy()))
    };
    let cd_prefix = cd_prefix_for_dir(dir);
    let cap_cd = path_for_cd(dir, capsule_path);
    let sig_flag_cd = sig_path
        .map(|p| format!(" --signature-file {}", path_for_cd(dir, p)))
        .unwrap_or_default();
    let jvm_check_extra = v2_ctx
        .map(build_jvm_v2_check_args)
        .filter(|args| !args.is_empty())
        .map(|args| {
            let quoted = args
                .iter()
                .map(|a| shell_quote_arg(a))
                .collect::<Vec<_>>()
                .join(" ");
            format!(" {quoted}")
        })
        .unwrap_or_default();
    let placeholder = shell_quote_arg("<pkg.Class#method>");
    let mut next = Vec::new();
    match (missing, target) {
        (Missing::Target | Missing::NotJvmTest, _) | (_, None) => {
            next.push(format!("rewind repro {cap}{dir_flag} --target {placeholder}"));
        }
        (Missing::PythonLaunch(_), Some(t)) => {
            let t = shell_quote_arg(t);
            next.push(format!(
                "{cd_prefix}rewind check --seeds 200{sig_flag_cd} -- {t}"
            ));
            next.push(format!(
                "{cd_prefix}rewind inspect why-no-repro --target {t} --capsule {cap_cd}"
            ));
        }
        (Missing::Launch(_), Some(t)) => {
            let t = shell_quote_arg(t);
            next.push(format!(
                "rewind repro {cap}{dir_flag} --target {t} --cp {}",
                shell_quote_arg("<CLASSPATH>")
            ));
            next.push(format!(
                "{cd_prefix}rewind check --seeds 200{jvm_check_extra}{sig_flag_cd} -- {t}"
            ));
        }
    }
    next
}

static NEXT_PY_UNINST_DIR_ID: AtomicU64 = AtomicU64::new(0);

struct TempDirCleanup(PathBuf);

impl Drop for TempDirCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn find_py_ext_end(s: &str) -> Option<usize> {
    let mut search_from = 0;
    while let Some(rel) = s[search_from..].find(".py") {
        let end = search_from + rel + 3;
        let next_ch = s[end..].chars().next();
        if next_ch.is_none_or(|c| matches!(c, ':' | ',' | '"' | '\'' | ')' | ' ' | '\t')) {
            return Some(end);
        }
        search_from = end;
    }
    None
}

fn extract_python_frame_parts(s: &str) -> Option<(&str, Option<&str>, Option<&str>)> {
    let py_end = find_py_ext_end(s)?;
    let before_ext = &s[..py_end];
    let file_basename = before_ext
        .rsplit(['/', '\\', '"', '\'', ' ', '\t'])
        .next()
        .filter(|b| b.ends_with(".py") && b.len() > 3)?;
    let rest = s[py_end..].trim();
    if rest.is_empty() {
        return Some((file_basename, None, None));
    }

    if let Some(after_colon) = rest.strip_prefix(':') {
        let mut parts = after_colon.splitn(2, ':');
        let first = parts.next().unwrap_or_default().trim();
        let second = parts.next().map(str::trim).filter(|v| !v.is_empty());
        if !first.is_empty() && first.chars().all(|c| c.is_ascii_digit()) {
            return Some((file_basename, Some(first), second));
        }
        return Some((file_basename, None, (!first.is_empty()).then_some(first)));
    }

    if let Some(line_pos) = rest.find("line ") {
        let after_line = rest[line_pos + 5..].trim_start();
        let digits_len = after_line
            .bytes()
            .take_while(|b| b.is_ascii_digit())
            .count();
        let line = (digits_len > 0).then_some(&after_line[..digits_len]);
        let func = after_line[digits_len..]
            .find(" in ")
            .map(|in_pos| after_line[digits_len + in_pos + 4..].trim())
            .filter(|f| !f.is_empty());
        return Some((file_basename, line, func));
    }

    let mut tokens = rest.split_whitespace();
    let first = tokens.next();
    let second = tokens.next();
    match first {
        Some(tok) if tok.chars().all(|c| c.is_ascii_digit()) => {
            Some((file_basename, Some(tok), second))
        }
        Some(tok) => Some((file_basename, None, Some(tok))),
        None => Some((file_basename, None, None)),
    }
}

fn contains_py_line_number(haystack: &str, line: &str) -> bool {
    if line.is_empty() {
        return true;
    }
    let mut offset = 0;
    while let Some(rel) = haystack[offset..].find(line) {
        let start = offset + rel;
        let end = start + line.len();
        let prev_ok = haystack[..start]
            .chars()
            .next_back()
            .is_none_or(|c| matches!(c, ':' | ' ' | '\t' | '\n'));
        let next_ok = haystack[end..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_ascii_alphanumeric());
        if prev_ok && next_ok {
            return true;
        }
        offset = end;
    }
    false
}

fn contains_py_func_name(haystack: &str, func: &str) -> bool {
    if func.is_empty() {
        return true;
    }
    let is_ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut offset = 0;
    while let Some(rel) = haystack[offset..].find(func) {
        let start = offset + rel;
        let end = start + func.len();
        let prev_ok = haystack[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !is_ident(c) && c != '/');
        let rest = &haystack[end..];
        let next_ok = rest
            .chars()
            .next()
            .is_none_or(|c| !is_ident(c))
            && !rest.starts_with(".py");
        if prev_ok && next_ok {
            return true;
        }
        offset = end;
    }
    false
}

fn stack_needle_matches_text(needle: &str, haystack: &str) -> bool {
    if haystack.contains(needle) {
        return true;
    }
    let needle_slash = needle.replace('\\', "/");
    let haystack_slash = haystack.replace('\\', "/");
    if haystack_slash.contains(&needle_slash) {
        return true;
    }
    let needle_space = needle_slash.replace(':', " ");
    let haystack_space = haystack_slash.replace(':', " ");
    if haystack_space.contains(&needle_space) {
        return true;
    }
    if let Some((file_base, line_opt, func_opt)) = extract_python_frame_parts(&needle_slash) {
        let file_ok = haystack_slash.contains(file_base);
        let func_ok = func_opt.is_none_or(|f| contains_py_func_name(&haystack_slash, f));
        let line_ok = line_opt.is_none_or(|l| contains_py_line_number(&haystack_slash, l));
        return file_ok && func_ok && line_ok;
    }
    false
}

fn matches_expected_signature_text(sig: &ExpectedSignature, text: &str) -> bool {
    if sig.is_empty() {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    if let Some(exc) = sig
        .exception_type
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !lower.contains(&exc.to_ascii_lowercase()) {
            return false;
        }
    }
    for item in &sig.stack_contains {
        let needle = item.trim().to_ascii_lowercase();
        if !needle.is_empty() && !stack_needle_matches_text(&needle, &lower) {
            return false;
        }
    }
    for item in &sig.assertion_contains {
        let needle = item.trim().to_ascii_lowercase();
        if !needle.is_empty() && !lower.contains(&needle) {
            return false;
        }
    }
    if let Some(st) = sig
        .rpc_status
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !lower.contains(&st.to_ascii_lowercase()) {
            return false;
        }
    }
    if let Some(m) = sig
        .rpc_method
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !lower.contains(&m.to_ascii_lowercase()) {
            return false;
        }
    }
    true
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct PyJunitTestCase {
    classname: String,
    name: String,
    skipped: bool,
    exc_type: Option<String>,
    message: Option<String>,
    body: Option<String>,
}

fn unescape_xml_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp..];
        if let Some(semi) = after.find(';') {
            let entity = &after[1..semi];
            let decoded = match entity {
                "lt" => Some('<'),
                "gt" => Some('>'),
                "amp" => Some('&'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16).ok().and_then(char::from_u32)
                }
                _ if entity.starts_with('#') => {
                    entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                }
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = &rest[amp + 1..];
    }
    out.push_str(rest);
    out
}

fn decode_xml_text_with_cdata(raw: &str) -> String {
    let mut out = String::new();
    let mut rest = raw;
    while let Some(start) = rest.find("<![CDATA[") {
        out.push_str(&unescape_xml_entities(&rest[..start]));
        let after = &rest[start + 9..];
        if let Some(end) = after.find("]]>") {
            out.push_str(&after[..end]);
            rest = &after[end + 3..];
        } else {
            out.push_str(after);
            rest = "";
            break;
        }
    }
    out.push_str(&unescape_xml_entities(rest));
    out
}

fn find_xml_tag_close(xml: &str, lt: usize) -> Option<usize> {
    let bytes = xml.as_bytes();
    let mut i = lt + 1;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(i),
            None => {}
        }
        i += 1;
    }
    None
}

fn parse_xml_attributes(attr_str: &str) -> BTreeMap<String, String> {
    let mut attrs = BTreeMap::new();
    let bytes = attr_str.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] == b'/' {
            break;
        }
        let name_start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' {
            i += 1;
        }
        let name = &attr_str[name_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let q = bytes[i];
        if q != b'"' && q != b'\'' {
            continue;
        }
        i += 1;
        let val_start = i;
        while i < bytes.len() && bytes[i] != q {
            i += 1;
        }
        let val = unescape_xml_entities(&attr_str[val_start..i]);
        if !name.is_empty() {
            attrs.insert(name.to_string(), val);
        }
        if i < bytes.len() {
            i += 1;
        }
    }
    attrs
}

fn find_closing_xml_tag(xml: &str, start: usize, tag_name: &str) -> Option<(usize, usize)> {
    let mut pos = start;
    let needle = format!("</{tag_name}");
    while pos < xml.len() {
        if xml[pos..].starts_with("<![CDATA[") {
            if let Some(end) = xml[pos + 9..].find("]]>") {
                pos = pos + 9 + end + 3;
                continue;
            }
            return None;
        }
        if let Some(rel) = xml[pos..].find(&needle) {
            let abs = pos + rel;
            let after = &xml[abs + needle.len()..];
            if let Some(gt_rel) = after.find('>') {
                if after[..gt_rel].trim().is_empty() {
                    return Some((abs, abs + needle.len() + gt_rel + 1));
                }
            }
            pos = abs + needle.len();
        } else {
            return None;
        }
    }
    None
}

fn parse_py_junit_xml_cases(xml: &str) -> Vec<PyJunitTestCase> {
    let mut cases = Vec::new();
    let mut current_tc: Option<PyJunitTestCase> = None;
    let mut pos = 0;

    while pos < xml.len() {
        let Some(rel_lt) = xml[pos..].find('<') else {
            break;
        };
        let lt = pos + rel_lt;
        if xml[lt..].starts_with("<![CDATA[") {
            if let Some(end) = xml[lt + 9..].find("]]>") {
                pos = lt + 9 + end + 3;
                continue;
            }
            break;
        }
        if xml[lt..].starts_with("<!--") {
            if let Some(end) = xml[lt + 4..].find("-->") {
                pos = lt + 4 + end + 3;
                continue;
            }
            break;
        }
        if xml[lt..].starts_with("<?") {
            if let Some(end) = xml[lt + 2..].find("?>") {
                pos = lt + 2 + end + 2;
                continue;
            }
            break;
        }
        let Some(gt) = find_xml_tag_close(xml, lt) else {
            break;
        };
        let tag_inner = xml[lt + 1..gt].trim();
        pos = gt + 1;
        if tag_inner.is_empty() {
            continue;
        }
        if let Some(closing_name) = tag_inner.strip_prefix('/') {
            if closing_name.trim() == "testcase" {
                if let Some(tc) = current_tc.take() {
                    cases.push(tc);
                }
            }
            continue;
        }

        let self_closing = tag_inner.ends_with('/');
        let clean = tag_inner.strip_suffix('/').unwrap_or(tag_inner).trim();
        let (tag_name, attr_part) = match clean.find(|c: char| c.is_ascii_whitespace()) {
            Some(ws) => (&clean[..ws], &clean[ws..]),
            None => (clean, ""),
        };

        match tag_name {
            "testcase" => {
                let attrs = parse_xml_attributes(attr_part);
                let tc = PyJunitTestCase {
                    classname: attrs.get("classname").cloned().unwrap_or_default(),
                    name: attrs.get("name").cloned().unwrap_or_default(),
                    skipped: false,
                    exc_type: None,
                    message: None,
                    body: None,
                };
                if self_closing {
                    cases.push(tc);
                } else {
                    current_tc = Some(tc);
                }
            }
            "skipped" => {
                if let Some(ref mut tc) = current_tc {
                    tc.skipped = true;
                }
                if !self_closing {
                    if let Some((_, end_close)) = find_closing_xml_tag(xml, pos, "skipped") {
                        pos = end_close;
                    }
                }
            }
            "failure" | "error" => {
                let attrs = parse_xml_attributes(attr_part);
                let exc_type = attrs
                    .get("type")
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let message = attrs
                    .get("message")
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let body = if self_closing {
                    None
                } else if let Some((close_start, close_end)) =
                    find_closing_xml_tag(xml, pos, tag_name)
                {
                    let raw_body = &xml[pos..close_start];
                    pos = close_end;
                    let decoded = decode_xml_text_with_cdata(raw_body);
                    (!decoded.trim().is_empty()).then_some(decoded)
                } else {
                    None
                };
                if let Some(ref mut tc) = current_tc {
                    if tc.exc_type.is_none() && tc.message.is_none() && tc.body.is_none() {
                        tc.exc_type = exc_type;
                        tc.message = message;
                        tc.body = body;
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(tc) = current_tc.take() {
        cases.push(tc);
    }
    cases
}

fn normalize_py_nodeid(raw: &str) -> String {
    let mut s = raw.trim().replace('\\', "/");
    while let Some(stripped) = s.strip_prefix("./") {
        s = stripped.to_string();
    }
    s
}

fn pytest_nodeid_matches_target(candidate: &str, target: &str) -> bool {
    let cand = normalize_py_nodeid(candidate);
    let tgt = normalize_py_nodeid(target);
    if cand.is_empty() || tgt.is_empty() {
        return false;
    }
    if cand == tgt {
        return true;
    }
    let cand_parts = rewindpy_cli::project::split_nodeid_outside_brackets(&cand);
    let tgt_parts = rewindpy_cli::project::split_nodeid_outside_brackets(&tgt);
    if cand_parts.is_empty() || tgt_parts.is_empty() || cand_parts.len() < tgt_parts.len() {
        return false;
    }
    // Any explicit `[param]` in `target` requires an exact nodeid match (handled by `cand == tgt`).
    if tgt_parts.iter().any(|p| p.contains('[')) {
        return false;
    }
    if cand_parts.len() == tgt_parts.len() {
        let last_idx = tgt_parts.len() - 1;
        if cand_parts[..last_idx] != tgt_parts[..last_idx] {
            return false;
        }
        return cand_parts[last_idx] == tgt_parts[last_idx]
            || cand_parts[last_idx]
                .split_once('[')
                .is_some_and(|(base, _)| base == tgt_parts[last_idx]);
    }
    // File-level (`test_x.py`) or class-level (`test_x.py::TestExample`) containment.
    cand_parts[..tgt_parts.len()] == tgt_parts[..]
}

fn match_junit_class_prefix(classname: &str, mod_dot: &str, class_parts: &[&str]) -> Option<Vec<String>> {
    let mod_leaf = mod_dot.rsplit('.').next().unwrap_or(mod_dot);
    let mut mod_variants = vec![mod_dot.to_string()];
    if mod_leaf != mod_dot {
        mod_variants.push(mod_leaf.to_string());
    }

    for mod_v in mod_variants {
        let target_cls = if class_parts.is_empty() {
            mod_v.clone()
        } else {
            format!("{mod_v}.{}", class_parts.join("."))
        };
        if classname == target_cls || classname.ends_with(&format!(".{target_cls}")) {
            return Some(class_parts.iter().map(|s| (*s).to_string()).collect());
        }
        if let Some(rest) = classname.strip_prefix(&format!("{target_cls}.")) {
            let mut out: Vec<String> = class_parts.iter().map(|s| (*s).to_string()).collect();
            out.extend(rest.split('.').filter(|s| !s.is_empty()).map(str::to_string));
            return Some(out);
        }
        if let Some((_, rest)) = classname.split_once(&format!(".{target_cls}.")) {
            let mut out: Vec<String> = class_parts.iter().map(|s| (*s).to_string()).collect();
            out.extend(rest.split('.').filter(|s| !s.is_empty()).map(str::to_string));
            return Some(out);
        }
    }
    None
}

fn junit_target_matches_case(classname: &str, name: &str, target: &str) -> Option<String> {
    let norm = normalize_py_nodeid(target);
    let parts = rewindpy_cli::project::split_nodeid_outside_brackets(&norm);
    let file_part = parts.first()?.trim();
    if file_part.is_empty() {
        return None;
    }
    let mod_base = file_part
        .strip_suffix("/__init__.py")
        .or_else(|| file_part.strip_suffix(".py"))
        .unwrap_or(file_part);
    let mod_dot = mod_base.replace('/', ".");

    if parts.len() == 1 {
        if let Some(matched_classes) = match_junit_class_prefix(classname, &mod_dot, &[]) {
            return Some(if matched_classes.is_empty() {
                format!("{file_part}::{name}")
            } else {
                format!("{file_part}::{}::{name}", matched_classes.join("::"))
            });
        }
        return None;
    }

    let class_parts = &parts[1..parts.len() - 1];
    let fn_spec = parts.last()?;
    let target_cls = if class_parts.is_empty() {
        mod_dot.clone()
    } else {
        format!("{mod_dot}.{}", class_parts.join("."))
    };

    let class_matches = if classname == target_cls {
        true
    } else if class_parts.is_empty() {
        classname.ends_with(&format!(".{target_cls}"))
            || target_cls.ends_with(&format!(".{classname}"))
    } else {
        let cls_suffix = class_parts.join(".");
        classname.ends_with(&format!(".{target_cls}"))
            || (classname.ends_with(&format!(".{cls_suffix}"))
                && target_cls.ends_with(&format!(".{classname}")))
    };
    let name_matches = if fn_spec.contains('[') {
        name == *fn_spec
    } else {
        name == *fn_spec || name.starts_with(&format!("{fn_spec}["))
    };
    if class_matches && name_matches {
        return Some(if class_parts.is_empty() {
            format!("{file_part}::{name}")
        } else {
            format!("{file_part}::{}::{name}", class_parts.join("::"))
        });
    }

    // Class-level selector (`test_x.py::TestExample` or `test_x.py::Outer::Inner`): match all
    // test functions inside that class (and any nested classes).
    if !fn_spec.contains('[') {
        if let Some(matched_classes) = match_junit_class_prefix(classname, &mod_dot, &parts[1..]) {
            return Some(format!("{file_part}::{}::{name}", matched_classes.join("::")));
        }
    }
    None
}

fn resolve_pytest_junit_node_id(
    work_dir: &Path,
    targets: &[&str],
    classname: &str,
    name: &str,
) -> String {
    let cls = classname.trim();
    let tc_name = name.trim();
    if rewindpy_cli::project::split_nodeid_outside_brackets(tc_name).len() > 1 {
        return normalize_py_nodeid(tc_name);
    }
    for &t in targets {
        if let Some(matched) = junit_target_matches_case(cls, tc_name, t) {
            return matched;
        }
    }
    if tc_name.is_empty() {
        return String::new();
    }
    if cls.is_empty() {
        if tc_name.contains(".py")
            || rewindpy_cli::project::split_nodeid_outside_brackets(tc_name).len() > 1
        {
            return normalize_py_nodeid(tc_name);
        }
        return String::new();
    }

    let segs: Vec<&str> = cls.split('.').filter(|s| !s.is_empty()).collect();
    if segs.is_empty() {
        return String::new();
    }
    for i in (1..=segs.len()).rev() {
        let rel = segs[..i].join("/");
        let py_rel = format!("{rel}.py");
        if work_dir.join(&py_rel).is_file() {
            return if i == segs.len() {
                format!("{py_rel}::{tc_name}")
            } else {
                format!("{py_rel}::{}::{tc_name}", segs[i..].join("::"))
            };
        }
        let init_rel = format!("{rel}/__init__.py");
        if work_dir.join(&init_rel).is_file() {
            return if i == segs.len() {
                format!("{init_rel}::{tc_name}")
            } else {
                format!("{init_rel}::{}::{tc_name}", segs[i..].join("::"))
            };
        }
    }

    if let Some(class_idx) = segs
        .iter()
        .position(|s| s.chars().next().is_some_and(|c| c.is_ascii_uppercase()))
    {
        if class_idx > 0 {
            let py_rel = format!("{}.py", segs[..class_idx].join("/"));
            return format!("{py_rel}::{}::{tc_name}", segs[class_idx..].join("::"));
        }
    }
    format!("{}.py::{tc_name}", segs.join("/"))
}

fn parse_exc_and_message_line(text: &str) -> (Option<String>, Option<String>) {
    let body = text.trim();
    if body.is_empty() {
        return (None, None);
    }
    if let Some((exc, msg)) = body.split_once(':') {
        let exc = exc.trim();
        if !exc.is_empty() && !exc.contains(char::is_whitespace) {
            let m = msg.trim();
            return (
                Some(exc.to_string()),
                (!m.is_empty()).then(|| m.to_string()),
            );
        }
    }
    (None, Some(body.to_string()))
}

fn extract_pytest_failure_from_text(
    test_id: &str,
    primary: &str,
    secondary: &str,
) -> UninstrumentedTestFailure {
    let mut failure_class = None;
    let mut message = None;
    for line in primary.lines().chain(secondary.lines()) {
        let trimmed = line.trim();
        let after_e = trimmed.strip_prefix("E   ").map(str::trim);
        let candidate = after_e.or_else(|| {
            trimmed
                .strip_prefix("FAILED ")
                .or_else(|| trimmed.strip_prefix("ERROR "))
                .and_then(|rest| rest.split_once(" - "))
                .map(|(_, rhs)| rhs.trim())
        });
        if let Some(body) = candidate {
            let (exc, msg) = parse_exc_and_message_line(body);
            if exc.is_some() || msg.is_some() {
                failure_class = exc;
                message = msg;
                break;
            }
        }
    }
    let stack_excerpt = primary
        .lines()
        .chain(secondary.lines())
        .rev()
        .take(16)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n");
    UninstrumentedTestFailure {
        test_id: test_id.to_string(),
        failure_class,
        message,
        stack_excerpt,
    }
}

fn extract_pytest_failure_details(
    exc_type: Option<&str>,
    msg_attr: Option<&str>,
    body: Option<&str>,
) -> (Option<String>, Option<String>, String) {
    let mut failure_class = exc_type
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut message = None;

    if let Some(raw_msg) = msg_attr.map(str::trim).filter(|s| !s.is_empty()) {
        let (parsed_exc, parsed_msg) = parse_exc_and_message_line(raw_msg);
        if failure_class.is_none() {
            failure_class = parsed_exc;
        }
        message = parsed_msg.or_else(|| Some(raw_msg.to_string()));
    }

    if let Some(b) = body {
        let from_body = extract_pytest_failure_from_text("", b, "");
        if failure_class.is_none() {
            failure_class = from_body.failure_class;
        }
        if message.is_none() {
            message = from_body.message;
        }
        return (failure_class, message, from_body.stack_excerpt);
    }

    let synthetic_excerpt = match (failure_class.as_deref(), message.as_deref()) {
        (Some(c), Some(m)) => format!("{c}: {m}"),
        (Some(c), None) => c.to_string(),
        (None, Some(m)) => m.to_string(),
        (None, None) => String::new(),
    };
    (failure_class, message, synthetic_excerpt)
}

fn is_valid_pytest_line_nodeid(raw: &str, targets: &[&str]) -> bool {
    let norm = normalize_py_nodeid(raw);
    if norm.is_empty() {
        return false;
    }
    rewindpy_cli::project::split_nodeid_outside_brackets(&norm).len() > 1
        || norm.ends_with(".py")
        || targets.iter().any(|t| normalize_py_nodeid(t) == norm)
}

fn parse_pytest_stdout_node_attribution_with_order(
    stdout: &str,
    stderr: &str,
    targets: &[&str],
    expect_failure: bool,
) -> (Vec<String>, Vec<UninstrumentedTestFailure>, Vec<String>) {
    let mut passed_tests = Vec::new();
    let mut failed_tests: Vec<UninstrumentedTestFailure> = Vec::new();
    let mut executed_order = Vec::new();

    for line in stdout.lines().chain(stderr.lines()) {
        let trimmed = line.trim();
        if let Some(rest) = trimmed
            .strip_prefix("FAILED ")
            .or_else(|| trimmed.strip_prefix("ERROR "))
        {
            let (raw_node, details_opt) = match rest.split_once(" - ") {
                Some((n, d)) => (n.trim(), Some(d.trim())),
                None => (rest.trim(), None),
            };
            if is_valid_pytest_line_nodeid(raw_node, targets) {
                let node_id = normalize_py_nodeid(raw_node);
                if !executed_order.contains(&node_id) {
                    executed_order.push(node_id.clone());
                }
                if !failed_tests.iter().any(|f| f.test_id == node_id) {
                    let (failure_class, message) = details_opt
                        .map(parse_exc_and_message_line)
                        .unwrap_or((None, None));
                    failed_tests.push(UninstrumentedTestFailure {
                        test_id: node_id,
                        failure_class,
                        message,
                        stack_excerpt: String::new(),
                    });
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("PASSED ") {
            let raw_node = rest.split_whitespace().next().unwrap_or("");
            if is_valid_pytest_line_nodeid(raw_node, targets) {
                let node_id = normalize_py_nodeid(raw_node);
                if !executed_order.contains(&node_id) {
                    executed_order.push(node_id.clone());
                }
                if !passed_tests.contains(&node_id) {
                    passed_tests.push(node_id);
                }
            }
        } else {
            // Support verbose pytest node lines (`nodeid PASSED|FAILED|ERROR [ 50%]`), while
            // never treating `SKIPPED` or `XFAIL` lines as executed.
            let mut parts = trimmed.split_whitespace();
            if let (Some(raw_node), Some(status)) = (parts.next(), parts.next()) {
                if is_valid_pytest_line_nodeid(raw_node, targets) {
                    let node_id = normalize_py_nodeid(raw_node);
                    match status {
                        "PASSED" => {
                            if !executed_order.contains(&node_id) {
                                executed_order.push(node_id.clone());
                            }
                            if !passed_tests.contains(&node_id) {
                                passed_tests.push(node_id);
                            }
                        }
                        "FAILED" | "ERROR" => {
                            if !executed_order.contains(&node_id) {
                                executed_order.push(node_id.clone());
                            }
                            if !failed_tests.iter().any(|f| f.test_id == node_id) {
                                failed_tests.push(UninstrumentedTestFailure {
                                    test_id: node_id,
                                    failure_class: None,
                                    message: None,
                                    stack_excerpt: String::new(),
                                });
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    if failed_tests.len() == 1 && failed_tests[0].stack_excerpt.is_empty() {
        let body_info = extract_pytest_failure_from_text(&failed_tests[0].test_id, stdout, stderr);
        if failed_tests[0].failure_class.is_none() {
            failed_tests[0].failure_class = body_info.failure_class;
        }
        if failed_tests[0].message.is_none() {
            failed_tests[0].message = body_info.message;
        }
        failed_tests[0].stack_excerpt = body_info.stack_excerpt;
    }

    if expect_failure && failed_tests.is_empty() {
        // Never blindly attribute an unidentifiable failure to `&plan.target`.
        failed_tests.push(extract_pytest_failure_from_text("", stdout, stderr));
    }

    (passed_tests, failed_tests, executed_order)
}

fn python_victim_failures<'a>(
    run: &'a UninstrumentedRunResult,
    victim: &str,
) -> Vec<&'a UninstrumentedTestFailure> {
    let matched: Vec<&'a UninstrumentedTestFailure> = run
        .failed_tests
        .iter()
        .filter(|f| pytest_nodeid_matches_target(&f.test_id, victim))
        .collect();
    if !matched.is_empty() {
        return matched;
    }
    // Only fall back to an unattributed failure when the run launched the victim alone.
    if run.order.len() == 1
        && pytest_nodeid_matches_target(&run.order[0], victim)
        && run.failed_tests.len() == 1
        && run.failed_tests[0].test_id.trim().is_empty()
    {
        return vec![&run.failed_tests[0]];
    }
    Vec::new()
}

fn python_victim_failure<'a>(
    run: &'a UninstrumentedRunResult,
    victim: &str,
) -> Option<&'a UninstrumentedTestFailure> {
    python_victim_failures(run, victim).into_iter().next()
}

fn python_victim_failure_matches_signature(
    run: &UninstrumentedRunResult,
    f: &UninstrumentedTestFailure,
    sig: &ExpectedSignature,
) -> bool {
    let mut matched = matches_expected_signature_text(sig, &python_failure_text(f));
    if !matched && f.stack_excerpt.trim().is_empty() && run.failed_tests.len() == 1 {
        matched = matches_expected_signature_text(sig, &format!("{}\n{}", run.stdout, run.stderr));
    }
    matched
}

fn python_failure_text(f: &UninstrumentedTestFailure) -> String {
    let mut parts = Vec::new();
    if let Some(c) = f.failure_class.as_deref().filter(|s| !s.is_empty()) {
        parts.push(c);
    }
    if let Some(m) = f.message.as_deref().filter(|s| !s.is_empty()) {
        parts.push(m);
    }
    if !f.stack_excerpt.trim().is_empty() {
        parts.push(f.stack_excerpt.as_str());
    }
    parts.join("\n")
}

fn python_failure_fingerprint(f: &UninstrumentedTestFailure) -> String {
    let class = f.failure_class.as_deref().unwrap_or("failure");
    match f.message.as_deref().map(str::trim).filter(|m| !m.is_empty()) {
        Some(m) => format!("{class}: {m}"),
        None => class.to_string(),
    }
}

fn classify_python_victim_outcome(
    run: &UninstrumentedRunResult,
    victim: &str,
    sig: Option<&ExpectedSignature>,
) -> VictimOutcome {
    if run.timed_out {
        return VictimOutcome::TimedOut;
    }
    if run.launch_error.is_some() || run.runner_started == Some(false) {
        return VictimOutcome::LaunchError;
    }
    if run.runner_started.is_none() {
        return VictimOutcome::Unknown;
    }
    let victim_failures = python_victim_failures(run, victim);
    if !victim_failures.is_empty() {
        let Some(sig) = sig.filter(|s| !s.is_empty()) else {
            return VictimOutcome::FailedMatching;
        };
        let matched = victim_failures
            .iter()
            .any(|f| python_victim_failure_matches_signature(run, f, sig));
        return if matched {
            VictimOutcome::FailedMatching
        } else {
            VictimOutcome::FailedUnmatched
        };
    }
    if run
        .passed_tests
        .iter()
        .any(|t| pytest_nodeid_matches_target(t, victim))
    {
        return VictimOutcome::Passed;
    }
    VictimOutcome::NotEntered
}

struct PythonUninstrumentedRun {
    result: UninstrumentedRunResult,
    /// Non-skipped tests observed executing, in execution order (from JUnit XML `<testcase>`
    /// sequence, falling back to stdout `PASSED`/`FAILED`/`ERROR` lines when JUnit lacks cases).
    executed_order: Vec<String>,
}

fn verify_predecessors_before_victim(
    executed_order: &[String],
    safe_prefix: &[String],
    target: &str,
) -> (Vec<String>, Option<String>, bool) {
    let Some((victim_pos, victim_exec_id)) = executed_order
        .iter()
        .enumerate()
        .find(|(_, id)| pytest_nodeid_matches_target(id, target))
    else {
        return (Vec::new(), None, false);
    };
    let preds: Vec<String> = executed_order[..victim_pos]
        .iter()
        .filter(|exec_id| {
            !pytest_nodeid_matches_target(exec_id, target)
                && safe_prefix
                    .iter()
                    .any(|pred| pytest_nodeid_matches_target(exec_id, pred))
        })
        .cloned()
        .collect();
    let verified = !preds.is_empty();
    (preds, Some(victim_exec_id.clone()), verified)
}

#[cfg_attr(not(test), allow(dead_code))]
fn run_python_pytest_uninstrumented(
    plan: &PythonReproPlan,
    targets: &[&str],
) -> Result<UninstrumentedRunResult> {
    Ok(run_python_pytest_uninstrumented_detailed(plan, targets)?.result)
}

fn run_python_pytest_uninstrumented_detailed(
    plan: &PythonReproPlan,
    targets: &[&str],
) -> Result<PythonUninstrumentedRun> {
    let tmp_dir = env::temp_dir().join(format!(
        "rewind-py-uninst-{}-{}",
        std::process::id(),
        NEXT_PY_UNINST_DIR_ID.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&tmp_dir).context("create uninstrumented python run dir")?;
    let _cleanup = TempDirCleanup(tmp_dir.clone());
    let stdout_path = tmp_dir.join("stdout.log");
    let stderr_path = tmp_dir.join("stderr.log");
    let junit_path = tmp_dir.join("junit.xml");

    let mut pp: Vec<PathBuf> = plan.pythonpath_entries.clone();
    if let Some(existing) = env::var_os("PYTHONPATH") {
        for p in env::split_paths(&existing) {
            if !pp.contains(&p) {
                pp.push(p);
            }
        }
    }
    let pythonpath = env::join_paths(&pp)
        .map(|os| os.to_string_lossy().into_owned())
        .unwrap_or_default();

    let mut cmd = Command::new(&plan.python_exe);
    cmd.current_dir(&plan.work_dir)
        .env_remove("REWIND_CONFIG")
        .env_remove("REWIND_RUN_DIR")
        .env("PYTHONUNBUFFERED", "1")
        .stdin(Stdio::null())
        .stdout(std::fs::File::create(&stdout_path)?)
        .stderr(std::fs::File::create(&stderr_path)?);
    if !pythonpath.is_empty() {
        cmd.env("PYTHONPATH", pythonpath);
    }
    if let Some(ref venv) = plan.venv_dir {
        cmd.env("VIRTUAL_ENV", venv);
        let bin_dir = if venv.join("bin").is_dir() {
            venv.join("bin")
        } else {
            venv.join("Scripts")
        };
        if bin_dir.is_dir() {
            let mut paths = vec![bin_dir];
            if let Some(existing) = env::var_os("PATH") {
                paths.extend(env::split_paths(&existing));
            }
            if let Ok(joined) = env::join_paths(paths) {
                cmd.env("PATH", joined);
            }
        }
    }
    cmd.args(["-m", "pytest", "-q"])
        .arg(format!("--junitxml={}", junit_path.display()))
        .arg("--")
        .args(targets);
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);

    let deadline = Duration::from_millis(wall_timeout_ms_from_env());
    let start = Instant::now();
    let child = cmd
        .spawn()
        .with_context(|| format!("failed to execute {}", plan.python_exe.display()))?;
    let mut guard = ChildKillGuard::from_group_leader(child);
    let wait = guard.wait_with_timeout(deadline)?;
    drop(guard);
    let duration_ms = start.elapsed().as_millis() as u64;
    let (passed, exit_code, timed_out) = match wait {
        WaitOutcome::Exited(status) => (status.success(), status.code(), false),
        WaitOutcome::TimedOut => (false, None, true),
    };
    let read = |p: &Path| {
        std::fs::read(p)
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default()
    };
    let stdout = read(&stdout_path);
    let stderr = read(&stderr_path);
    let order: Vec<String> = targets.iter().map(|s| (*s).to_string()).collect();

    if timed_out {
        return Ok(PythonUninstrumentedRun {
            result: UninstrumentedRunResult {
                passed: false,
                exit_code,
                stdout,
                stderr,
                duration_ms,
                order,
                runner_started: Some(true),
                timed_out: true,
                ..Default::default()
            },
            executed_order: Vec::new(),
        });
    }

    let junit_cases = if junit_path.is_file() {
        parse_py_junit_xml_cases(&read(&junit_path))
    } else {
        Vec::new()
    };
    let junit_had_cases = !junit_cases.is_empty();

    let mut junit_passed_tests = Vec::new();
    let mut junit_failed_tests = Vec::new();
    let mut junit_executed_order = Vec::new();
    if junit_had_cases {
        for tc in junit_cases {
            let node_id =
                resolve_pytest_junit_node_id(&plan.work_dir, targets, &tc.classname, &tc.name);
            let has_failure =
                tc.exc_type.is_some() || tc.message.is_some() || tc.body.is_some();
            if !tc.skipped && !node_id.is_empty() && !junit_executed_order.contains(&node_id) {
                junit_executed_order.push(node_id.clone());
            }
            if has_failure {
                let (failure_class, message, stack_excerpt) = extract_pytest_failure_details(
                    tc.exc_type.as_deref(),
                    tc.message.as_deref(),
                    tc.body.as_deref(),
                );
                junit_failed_tests.push(UninstrumentedTestFailure {
                    test_id: node_id,
                    failure_class,
                    message,
                    stack_excerpt,
                });
            } else if !tc.skipped && !node_id.is_empty() && !junit_passed_tests.contains(&node_id) {
                junit_passed_tests.push(node_id);
            }
        }
    }
    let has_junit_cases =
        !junit_passed_tests.is_empty() || !junit_failed_tests.is_empty() || junit_had_cases;
    let has_junit_executed = !junit_passed_tests.is_empty() || !junit_failed_tests.is_empty();

    let (stdout_passed, stdout_failed, _stdout_order) = if !passed && !has_junit_executed {
        parse_pytest_stdout_node_attribution_with_order(&stdout, &stderr, targets, false)
    } else {
        (Vec::new(), Vec::new(), Vec::new())
    };
    let has_stdout_executed = !stdout_passed.is_empty()
        || stdout_failed
            .iter()
            .any(|f| !f.test_id.trim().is_empty());
    let has_executed_evidence = has_junit_executed || has_stdout_executed;

    // pytest exit code 1 = test failure(s); codes 2..=5 or missing pytest module (when no
    // executed-test evidence exists) are launch/collection errors.
    let combined_lower = format!("{stdout}\n{stderr}").to_ascii_lowercase();
    let missing_pytest = !has_executed_evidence
        && (combined_lower.contains("no module named pytest")
            || combined_lower.contains("no module named 'pytest'"));
    let is_test_fail = !passed && exit_code == Some(1) && !missing_pytest;
    if !passed && !is_test_fail {
        let launch_err = stderr
            .lines()
            .chain(stdout.lines())
            .rev()
            .find(|l| !l.trim().is_empty())
            .map(|l| l.trim().to_string())
            .unwrap_or_else(|| format!("pytest exited with code {:?}", exit_code));
        return Ok(PythonUninstrumentedRun {
            result: UninstrumentedRunResult {
                passed: false,
                exit_code,
                stdout,
                stderr,
                duration_ms,
                order,
                runner_started: Some(false),
                launch_error: Some(launch_err),
                ..Default::default()
            },
            executed_order: Vec::new(),
        });
    }

    if has_junit_cases {
        let mut passed_tests = junit_passed_tests;
        let mut failed_tests = junit_failed_tests;
        let mut executed_order = junit_executed_order;
        if is_test_fail && failed_tests.is_empty() {
            let (extra_passed, extra_failed, extra_order) =
                parse_pytest_stdout_node_attribution_with_order(&stdout, &stderr, targets, true);
            for p in extra_passed {
                if !passed_tests.contains(&p) {
                    passed_tests.push(p);
                }
            }
            for node in extra_order {
                if !executed_order.contains(&node) {
                    executed_order.push(node);
                }
            }
            failed_tests = extra_failed;
        }
        let tests_executed = Some(passed_tests.len() + failed_tests.len());
        return Ok(PythonUninstrumentedRun {
            result: UninstrumentedRunResult {
                passed,
                exit_code,
                stdout,
                stderr,
                duration_ms,
                order,
                runner_started: Some(true),
                tests_executed,
                passed_tests,
                failed_tests,
                ..Default::default()
            },
            executed_order,
        });
    }

    if passed {
        let (stdout_passed, _, stdout_order) =
            parse_pytest_stdout_node_attribution_with_order(&stdout, &stderr, targets, false);
        let passed_tests = if !stdout_passed.is_empty() {
            stdout_passed
        } else {
            order.clone()
        };
        let tests_executed = Some(passed_tests.len());
        return Ok(PythonUninstrumentedRun {
            result: UninstrumentedRunResult {
                passed: true,
                exit_code,
                stdout,
                stderr,
                duration_ms,
                order: order.clone(),
                runner_started: Some(true),
                tests_executed,
                passed_tests,
                ..Default::default()
            },
            executed_order: stdout_order,
        });
    }

    let (passed_tests, failed_tests, stdout_order) =
        parse_pytest_stdout_node_attribution_with_order(&stdout, &stderr, targets, true);
    let tests_executed = Some(if passed_tests.is_empty() && failed_tests.is_empty() {
        targets.len()
    } else {
        passed_tests.len() + failed_tests.len()
    });
    Ok(PythonUninstrumentedRun {
        result: UninstrumentedRunResult {
            passed: false,
            exit_code,
            stdout,
            stderr,
            duration_ms,
            order,
            runner_started: Some(true),
            tests_executed,
            passed_tests,
            failed_tests,
            ..Default::default()
        },
        executed_order: stdout_order,
    })
}

fn parse_file_and_line(loc: &str) -> Option<(String, u32)> {
    let trimmed = loc.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(after_quote) = trimmed.strip_prefix("File \"") {
        if let Some((file, rest)) = after_quote.split_once('"') {
            if let Some(line_str) = rest.trim().strip_prefix(", line ") {
                let digits = line_str.split([',', ' ']).next().unwrap_or("").trim();
                if let Ok(line) = digits.parse::<u32>() {
                    if !file.trim().is_empty() && line > 0 {
                        return Some((file.trim().to_string(), line));
                    }
                }
            }
        }
    }
    if let (Some(open), Some(close)) = (trimmed.rfind('('), trimmed.rfind(')')) {
        if open < close {
            let inner = &trimmed[open + 1..close];
            if let Some((file, line_str)) = inner.rsplit_once(':') {
                if let Ok(line) = line_str.trim().parse::<u32>() {
                    if !file.trim().is_empty() && line > 0 {
                        return Some((file.trim().to_string(), line));
                    }
                }
            }
        }
    }
    let (file, line_str) = trimmed.rsplit_once(':')?;
    let line = line_str.trim().parse::<u32>().ok()?;
    if file.trim().is_empty() || line == 0 {
        return None;
    }
    Some((file.trim().to_string(), line))
}

fn parse_flipped_event_site(text: &str) -> Option<(Option<String>, String, u32)> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((head, after)) = trimmed.split_once(" at ") {
        let loc = after
            .split_once(" res=")
            .or_else(|| after.split_once(" ("))
            .map_or(after, |(loc, _)| loc);
        if let (Some(tid), Some((file, line))) = (
            head.split_whitespace().next().filter(|_| head.contains(' ')),
            parse_file_and_line(loc),
        ) {
            return Some((Some(tid.to_string()), file, line));
        }
    }
    let (thread, rest) = if let Some((tid, after)) = trimmed.split_once('@') {
        (Some(tid.trim().to_string()), after)
    } else {
        (None, trimmed)
    };
    let loc_part = rest.split('(').next().unwrap_or(rest).trim();
    let (file, line) = parse_file_and_line(loc_part)?;
    Some((thread, file, line))
}

fn classify_perturbation_flake_kind(factor: Option<&FactorIntervention>) -> FlakeKind {
    let Some(f) = factor else {
        return FlakeKind::Schedule;
    };
    let name = f.name.to_ascii_lowercase();
    if f.kind == "env" || name == "scrub_env" || name == "hermetic_fs" {
        FlakeKind::Environment
    } else if name.contains("order")
        || name == "listdir_shuffle"
        || name == "collection_shuffle"
        || name == "shuffle_classpath"
    {
        FlakeKind::Order
    } else if name.contains("clock")
        || name.contains("time")
        || name.contains("sleep")
        || name == "step_cost_ns"
    {
        FlakeKind::Time
    } else {
        FlakeKind::Schedule
    }
}

fn map_proof_to_repro_verdict(proof: &CausalProof) -> ReproVerdict {
    if proof.verdict.is_proven() && proof.signature_matched == Some(false) {
        return ReproVerdict::FlakeSuspected {
            reason: format!(
                "The proof ({}) explains a failure that does not match the capsule's expected signature, so it is not a proof of the capsule failure: {}",
                proof.verdict.as_str(),
                proof.explanation
            ),
        };
    }
    match proof.verdict {
        ProofVerdict::ProvenCausal => ReproVerdict::FlakeProven {
            kind: FlakeKind::Schedule,
        },
        ProofVerdict::ProvenPerturbationCausal => ReproVerdict::FlakeProven {
            kind: classify_perturbation_flake_kind(proof.factor.as_ref()),
        },
        ProofVerdict::ProvenInputCausal => ReproVerdict::FlakeProven {
            kind: FlakeKind::Environment,
        },
        ProofVerdict::ProvenBuildCausal => ReproVerdict::FlakeProven {
            kind: FlakeKind::Order,
        },
        ProofVerdict::ProvenDeterministic => ReproVerdict::DeterministicFailure,
        ProofVerdict::Inconclusive | ProofVerdict::Fixed => {
            if proof.cause_kind == "environment_failure" {
                ReproVerdict::Infrastructure {
                    signature_ids: vec!["environment_failure".to_string()],
                    summary: proof.explanation.clone(),
                }
            } else {
                ReproVerdict::FlakeSuspected {
                    reason: proof.explanation.clone(),
                }
            }
        }
    }
}

fn build_python_culprit_ranges(
    plan: &PythonReproPlan,
    proof: Option<&CausalProof>,
    allow_proven: bool,
) -> Vec<CulpritRange> {
    let mut out = Vec::new();
    let mut seen: BTreeSet<(String, u32, Option<String>)> = BTreeSet::new();

    if allow_proven {
        if let Some((p, pv)) = proof
            .filter(|p| p.verdict.is_proven())
            .and_then(|p| p.pivot.as_ref().map(|pv| (p, pv)))
        {
            let res = p
                .flipped_order
                .as_ref()
                .map(|f| f.shared_resource.clone())
                .filter(|s| !s.is_empty());
            for (role, tid, loc, op, who) in [
                ("pivot_pass", &pv.pass_tid, &pv.pass_loc, &pv.pass_op, "Passing"),
                ("pivot_fail", &pv.fail_tid, &pv.fail_loc, &pv.fail_op, "Failing"),
            ] {
                if let Some((file, line)) = parse_file_and_line(loc) {
                    let thread = (!tid.is_empty()).then(|| tid.clone());
                    seen.insert((file.clone(), line, thread.clone()));
                    out.push(CulpritRange {
                        file,
                        start_line: line,
                        end_line: line,
                        thread,
                        role: role.to_string(),
                        resource: res.clone(),
                        step: Some(pv.step),
                        proven: true,
                        label: "proven".to_string(),
                        rank: None,
                        detail: format!("{who} twin chose {tid} at step {} ({op})", pv.step),
                    });
                }
            }
            if let Some(ref flipped) = p.flipped_order {
                for (role, txt) in [
                    ("flipped_first", &flipped.first_event),
                    ("flipped_second", &flipped.second_event),
                ] {
                    if let Some((thread, file, line)) = parse_flipped_event_site(txt) {
                        if seen.insert((file.clone(), line, thread.clone())) {
                            out.push(CulpritRange {
                                file,
                                start_line: line,
                                end_line: line,
                                thread,
                                role: role.to_string(),
                                resource: res.clone(),
                                step: Some(pv.step),
                                proven: true,
                                label: "proven".to_string(),
                                rank: None,
                                detail: format!(
                                    "Inverted ordering on '{}' ({txt})",
                                    flipped.shared_resource
                                ),
                            });
                        }
                    }
                }
            }
        }
    }

    let mut rank = 1usize;
    for frame in &plan.capsule.failure_anchor.stack_frames {
        if let Some((file, line)) = parse_file_and_line(frame) {
            if seen.insert((file.clone(), line, None)) {
                out.push(CulpritRange {
                    file,
                    start_line: line,
                    end_line: line,
                    thread: None,
                    role: "stack_frame".to_string(),
                    resource: None,
                    step: None,
                    proven: false,
                    label: "candidate".to_string(),
                    rank: Some(rank),
                    detail: format!("Capsule failure anchor frame: {}", frame.trim()),
                });
                rank += 1;
            }
        }
    }
    out
}

fn finish_python_repro_report(
    report: &ReproReport,
    json_mode: bool,
    out: &mut impl std::io::Write,
) -> Result<i32> {
    super::emit_repro_output(report, json_mode, out)?;
    Ok(super::repro_verdict_exit_code(&report.verdict))
}

fn finalize_python_stage5_verdict(
    proof: &CausalProof,
    iso_passed_runs: usize,
    guided_saw_pass: bool,
    guided_passed_runs: usize,
    effective_sig: Option<&ExpectedSignature>,
    failing_run_id: &str,
) -> (ReproVerdict, String, bool) {
    let mut verdict = map_proof_to_repro_verdict(proof);
    let mut detail = proof.explanation.clone();
    if verdict == ReproVerdict::DeterministicFailure {
        if iso_passed_runs > 0 || guided_saw_pass || guided_passed_runs > 0 {
            let reason = match (
                iso_passed_runs > 0,
                guided_saw_pass || guided_passed_runs > 0,
            ) {
                (true, true) => format!(
                    "Stage 5 returned ProvenDeterministic on {failing_run_id}, but isolated Stage 2 observed {iso_passed_runs} passing run(s) and Stage 4 observed {guided_passed_runs} passing run(s); downgrading from deterministic_failure to flake_suspected ({})",
                    proof.explanation
                ),
                (true, false) => format!(
                    "Stage 5 returned ProvenDeterministic on {failing_run_id}, but isolated Stage 2 already observed {iso_passed_runs} passing victim run(s); downgrading from deterministic_failure to flake_suspected ({})",
                    proof.explanation
                ),
                (false, true) => format!(
                    "Stage 5 returned ProvenDeterministic on {failing_run_id}, but Stage 4 already observed {guided_passed_runs} passing run(s) under schedule/perturbation variation; downgrading from deterministic_failure to flake_suspected ({})",
                    proof.explanation
                ),
                (false, false) => unreachable!(),
            };
            detail = reason.clone();
            verdict = ReproVerdict::FlakeSuspected { reason };
        } else if effective_sig.is_some() && proof.signature_matched != Some(true) {
            let reason = format!(
                "Stage 5 returned ProvenDeterministic on {failing_run_id}, but signature match against the capsule's expected signature was not confirmed; downgrading from deterministic_failure to flake_suspected ({})",
                proof.explanation
            );
            detail = reason.clone();
            verdict = ReproVerdict::FlakeSuspected { reason };
        } else if !proof.verification.fail_replayed_identical {
            let reason = format!(
                "Stage 5 returned ProvenDeterministic on {failing_run_id}, but cold replay verification was not confirmed identical; downgrading from deterministic_failure to flake_suspected ({})",
                proof.explanation
            );
            detail = reason.clone();
            verdict = ReproVerdict::FlakeSuspected { reason };
        }
    }
    let allow_proven = proof.verdict.is_proven()
        && !matches!(verdict, ReproVerdict::FlakeSuspected { .. })
        && proof.signature_matched != Some(false)
        && (effective_sig.is_none() || proof.signature_matched == Some(true));
    (verdict, detail, allow_proven)
}

/// Reproduce an imported Python/pytest `capsule-v2.bin` anchor end-to-end.
pub fn run_python_v2_repro(
    args: &ReproArgs,
    capsule_path: &Path,
    plan: &PythonReproPlan,
    cli_expected_sig: Option<ExpectedSignature>,
) -> Result<i32> {
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    run_python_v2_repro_to(args, capsule_path, plan, cli_expected_sig, &mut out)
}

pub(crate) fn run_python_v2_repro_to(
    args: &ReproArgs,
    capsule_path: &Path,
    plan: &PythonReproPlan,
    cli_expected_sig: Option<ExpectedSignature>,
    out: &mut impl std::io::Write,
) -> Result<i32> {
    let effective_sig = cli_expected_sig
        .filter(|s| !s.is_empty())
        .or_else(|| plan.capsule_signature.clone().filter(|s| !s.is_empty()));
    let store_dir = resolve_store_with_workdir(args.store.as_deref(), Some(&args.dir));
    let store = RunStore::new(store_dir.clone());
    let cd_prefix = cd_prefix_for_dir(&args.dir);
    let store_flag_str = if args.store.is_some() || args.dir != Path::new(".") {
        format!(" --store {}", shell_quote_arg(&store_dir.to_string_lossy()))
    } else {
        String::new()
    };
    let quoted_target = shell_quote_arg(&plan.target);

    let anchor = &plan.capsule.failure_anchor;
    let mut stages = vec![ReproStageRecord {
        stage: 0,
        name: "capsule_decode".to_string(),
        status: "ok".to_string(),
        detail: format!(
            "rewind-capsule-v2 (RWCAP002) Python failure anchor: target={}, exception={}, stackFrames={}, workerPrefixTests={}",
            plan.target,
            if anchor.exception_class.is_empty() {
                "not recorded"
            } else {
                anchor.exception_class.as_str()
            },
            anchor.stack_frames.len(),
            plan.worker_prefix_tests.len()
        ),
    }];

    // Stage 1: Environment comparison (Python version & OS).
    let mut env_mismatches = Vec::new();
    if let Some(rec_py) = recorded_prop(&plan.capsule, &["python.version"]) {
        let rec_mm: Vec<&str> = rec_py.split('.').take(2).collect();
        let loc_mm: Vec<&str> = plan.python_version.split('.').take(2).collect();
        let version_match = if rec_mm.len() >= 2 && loc_mm.len() >= 2 {
            rec_mm == loc_mm
        } else {
            rec_py.trim() == plan.python_version.trim()
        };
        if !version_match {
            env_mismatches.push(format!(
                "pythonVersionMismatch: capsule={rec_py}, actual={}",
                plan.python_version
            ));
        }
    }
    let local_os = normalize_os_name(std::env::consts::OS);
    if let Some(rec_os_raw) = recorded_prop(&plan.capsule, &["sys.platform", "os.name"]) {
        let rec_os = normalize_os_name(&rec_os_raw);
        if !rec_os.is_empty() && rec_os != local_os {
            env_mismatches.push(format!(
                "osMismatch: capsule={rec_os_raw} ({rec_os}), actual={} ({local_os})",
                std::env::consts::OS
            ));
        }
    }
    stages.push(ReproStageRecord {
        stage: 1,
        name: "env_compare".to_string(),
        status: if env_mismatches.is_empty() {
            "ok"
        } else {
            "mismatch"
        }
        .to_string(),
        detail: if env_mismatches.is_empty() {
            format!("Matched OS={local_os}, Python={}", plan.python_version)
        } else {
            env_mismatches.join("; ")
        },
    });

    let mut report = ReproReport {
        schema_version: REPRO_SCHEMA_VERSION.to_string(),
        verdict: ReproVerdict::Inconclusive {
            reason: String::new(),
        },
        target: plan.target.clone(),
        capsule_path: capsule_path.to_path_buf(),
        env_mismatches,
        signatures: Vec::new(),
        launch_plan: None,
        stages,
        uninstrumented_runs: Vec::new(),
        order_probe: None,
        guided_outcome: None,
        proof: None,
        failing_run_id: None,
        culprit_ranges: Vec::new(),
        next_commands: Vec::new(),
        expected_signature: effective_sig.clone(),
        signature_matched_runs: 0,
        unmatched_failures: 0,
    };

    let finish = |report: &ReproReport, out: &mut _| finish_python_repro_report(report, args.json, out);

    // Stage 2: Uninstrumented isolated baseline (up to 2 runs).
    const BASELINE_RUNS: usize = 2;
    let mut iso_pass = 0usize;
    let mut iso_matched_fail = 0usize;
    let mut iso_unmatched_fail = 0usize;
    let mut iso_timeouts = 0usize;
    let mut iso_launch_errors = 0usize;
    let mut iso_not_entered = 0usize;
    let mut iso_outcomes = Vec::with_capacity(BASELINE_RUNS);
    let mut victim_fingerprints: BTreeSet<String> = BTreeSet::new();

    for _ in 0..BASELINE_RUNS {
        let res = run_python_pytest_uninstrumented(plan, &[plan.target.as_str()])?;
        let outcome = classify_python_victim_outcome(&res, &plan.target, effective_sig.as_ref());
        match outcome {
            VictimOutcome::Passed => iso_pass += 1,
            VictimOutcome::FailedMatching => {
                iso_matched_fail += 1;
                let matching_failure = python_victim_failures(&res, &plan.target)
                    .into_iter()
                    .find(|f| {
                        effective_sig.as_ref().is_none_or(|sig| {
                            python_victim_failure_matches_signature(&res, f, sig)
                        })
                    })
                    .or_else(|| python_victim_failure(&res, &plan.target));
                if let Some(f) = matching_failure {
                    victim_fingerprints.insert(python_failure_fingerprint(f));
                }
            }
            VictimOutcome::FailedUnmatched => iso_unmatched_fail += 1,
            VictimOutcome::TimedOut => iso_timeouts += 1,
            VictimOutcome::LaunchError | VictimOutcome::Unknown => iso_launch_errors += 1,
            VictimOutcome::NotEntered => iso_not_entered += 1,
        }
        iso_outcomes.push(outcome);
        report.uninstrumented_runs.push(res);
    }

    if effective_sig.is_some() {
        report.signature_matched_runs += iso_matched_fail;
        report.unmatched_failures += iso_unmatched_fail;
    }

    let iso_fail = iso_matched_fail + iso_unmatched_fail;
    if iso_pass == 0 && iso_fail == 0 && (iso_launch_errors + iso_timeouts + iso_not_entered > 0) {
        let mut ids = Vec::new();
        if iso_launch_errors > 0 {
            ids.push("rerun_launch_error".to_string());
        }
        if iso_timeouts > 0 {
            ids.push("rerun_timeout".to_string());
        }
        if iso_not_entered > 0 {
            ids.push("victim_not_entered".to_string());
        }
        let first_err = report
            .uninstrumented_runs
            .iter()
            .zip(&iso_outcomes)
            .find_map(|(r, o)| match o {
                VictimOutcome::TimedOut => Some(format!("pytest timed out after {}ms", r.duration_ms)),
                VictimOutcome::NotEntered => Some(format!(
                    "pytest started but {} did not run (tests executed: {})",
                    plan.target,
                    r.tests_executed.unwrap_or(0)
                )),
                _ => r.launch_error.clone(),
            })
            .unwrap_or_else(|| "pytest launch failed".to_string());
        report.stages.push(ReproStageRecord {
            stage: 2,
            name: "baseline_isolated".to_string(),
            status: "launch_error".to_string(),
            detail: format!(
                "{}/{BASELINE_RUNS} baseline runs never entered {}: {first_err}",
                iso_launch_errors + iso_timeouts + iso_not_entered,
                plan.target
            ),
        });
        report.verdict = ReproVerdict::Infrastructure {
            signature_ids: ids,
            summary: first_err,
        };
        report.next_commands = vec![format!(
            "{cd_prefix}rewind build diagnose --dir {}",
            shell_quote_arg(&args.dir.to_string_lossy())
        )];
        return finish(&report, out);
    }

    if iso_matched_fail == 0 && iso_pass == 0 && iso_unmatched_fail > 0 {
        let reason = format!(
            "Capsule failure not reproduced: {iso_unmatched_fail}/{BASELINE_RUNS} uninstrumented rerun(s) failed {} with a different failure than the expected signature ({})",
            plan.target,
            effective_sig
                .as_ref()
                .map(|s| s.describe())
                .unwrap_or_default()
        );
        report.stages.push(ReproStageRecord {
            stage: 2,
            name: "baseline_isolated".to_string(),
            status: "different_failure".to_string(),
            detail: reason.clone(),
        });
        report.verdict = ReproVerdict::Inconclusive { reason };
        report.culprit_ranges = build_python_culprit_ranges(plan, None, false);
        report.next_commands = vec![
            format!("{cd_prefix}rewind inspect why-no-repro --target {quoted_target}"),
            format!("{cd_prefix}rewind check --seeds 200 -- {quoted_target}"),
        ];
        return finish(&report, out);
    }

    let all_matching_consistent = iso_matched_fail == BASELINE_RUNS
        && (effective_sig.is_some() || victim_fingerprints.len() <= 1);
    let all_uninstrumented_failed = iso_matched_fail == BASELINE_RUNS && iso_pass == 0;
    let partial_uninstrumented_failure = iso_matched_fail > 0 && iso_matched_fail < BASELINE_RUNS;
    let stage2_status = if all_matching_consistent && all_uninstrumented_failed {
        "all_failed"
    } else if all_uninstrumented_failed {
        "differing_failures"
    } else if iso_pass == BASELINE_RUNS {
        "all_passed"
    } else if partial_uninstrumented_failure {
        "intermittent"
    } else {
        "not_reproduced"
    };
    let stage2_detail = if all_matching_consistent && all_uninstrumented_failed {
        format!(
            "failed {iso_matched_fail}/{BASELINE_RUNS} uninstrumented pytest runs for {}; continuing to Stage 4 instrumented schedule/perturbation exploration before ruling out flakiness",
            plan.target
        )
    } else {
        format!("{iso_matched_fail}/{BASELINE_RUNS} matching failure(s), {iso_pass} pass(es)")
    };
    report.stages.push(ReproStageRecord {
        stage: 2,
        name: "baseline_isolated".to_string(),
        status: stage2_status.to_string(),
        detail: stage2_detail,
    });

    // Stage 3: Order probe using recorded workerPrefixTests (when isolated passed at least once).
    let safe_prefix: Vec<String> = plan
        .worker_prefix_tests
        .iter()
        .map(|s| s.trim())
        .filter(|s| !pytest_nodeid_matches_target(s, &plan.target) && validate_target(s).is_ok())
        .map(str::to_string)
        .collect();
    let safe_prefix = if safe_prefix.len() > 64 {
        safe_prefix[safe_prefix.len() - 64..].to_vec()
    } else {
        safe_prefix
    };

    let mut order_suspected = false;
    let mut unpreceded_order_probe_fail = false;
    if !safe_prefix.is_empty() && iso_pass > 0 {
        const ORDER_RUNS: usize = 2;
        let mut order_vec = safe_prefix.clone();
        order_vec.push(plan.target.clone());
        let order_refs: Vec<&str> = order_vec.iter().map(String::as_str).collect();
        let mut order_matched_fail = 0usize;
        let mut verified_order_fail = 0usize;
        let mut order_unmatched_fail = 0usize;
        let mut order_pass = 0usize;
        let mut probe_runs = Vec::with_capacity(ORDER_RUNS);
        let mut verified_failing_order: Option<Vec<String>> = None;

        for idx in 0..ORDER_RUNS {
            let detailed = run_python_pytest_uninstrumented_detailed(plan, &order_refs)?;
            let outcome = classify_python_victim_outcome(
                &detailed.result,
                &plan.target,
                effective_sig.as_ref(),
            );
            let (exec_preds, victim_exec_id, preceded_by_pred) =
                verify_predecessors_before_victim(
                    &detailed.executed_order,
                    &safe_prefix,
                    &plan.target,
                );
            match outcome {
                VictimOutcome::Passed => order_pass += 1,
                VictimOutcome::FailedMatching => {
                    order_matched_fail += 1;
                    if preceded_by_pred {
                        verified_order_fail += 1;
                        if verified_failing_order.is_none() {
                            let mut actual_order = exec_preds;
                            actual_order.push(
                                victim_exec_id.unwrap_or_else(|| plan.target.clone()),
                            );
                            verified_failing_order = Some(actual_order);
                        }
                    }
                }
                VictimOutcome::FailedUnmatched => order_unmatched_fail += 1,
                VictimOutcome::TimedOut
                | VictimOutcome::LaunchError
                | VictimOutcome::Unknown
                | VictimOutcome::NotEntered => {}
            }
            let victim_entered = !matches!(
                outcome,
                VictimOutcome::TimedOut
                    | VictimOutcome::LaunchError
                    | VictimOutcome::Unknown
                    | VictimOutcome::NotEntered
            );
            let recorded_run_order = if !detailed.executed_order.is_empty() {
                detailed.executed_order
            } else {
                order_vec.clone()
            };
            probe_runs.push(OrderProbeRun {
                order: recorded_run_order,
                run_id: format!("order-{}", idx + 1),
                purpose: "prefix".to_string(),
                victim_outcome: outcome,
                victim_entered,
            });
        }

        if effective_sig.is_some() {
            report.signature_matched_runs += order_matched_fail;
            report.unmatched_failures += order_unmatched_fail;
        }

        let order_dependent = verified_order_fail == ORDER_RUNS
            && iso_pass == BASELINE_RUNS
            && verified_order_fail > 0;
        order_suspected = !order_dependent && verified_order_fail > 0 && iso_pass > 0;
        unpreceded_order_probe_fail = order_matched_fail > verified_order_fail;
        let detail = if order_matched_fail > verified_order_fail {
            format!(
                "prefix of {} test(s) before {}: {order_matched_fail}/{ORDER_RUNS} matching failure(s) ({verified_order_fail}/{ORDER_RUNS} with verified executed predecessor before victim), {order_pass} pass(es); isolated passed {iso_pass}/{BASELINE_RUNS} (recorded predecessors skipped, deselected, or reordered after victim)",
                safe_prefix.len(),
                plan.target
            )
        } else {
            format!(
                "prefix of {} test(s) before {}: {verified_order_fail}/{ORDER_RUNS} matching failure(s) with verified predecessor execution, {order_pass} pass(es); isolated passed {iso_pass}/{BASELINE_RUNS}",
                safe_prefix.len(),
                plan.target
            )
        };
        let probe_failing_order = verified_failing_order.clone().unwrap_or_default();
        let probe = OrderProbeResult {
            order_dependent,
            isolated_passed: Some(iso_pass > 0 && iso_fail == 0),
            shuffled_failures: verified_order_fail,
            shuffled_passes: order_pass,
            polluter: None,
            detail: detail.clone(),
            isolated_passes: iso_pass,
            isolated_failures: iso_fail,
            failing_order: probe_failing_order.clone(),
            runs: probe_runs,
        };
        report.order_probe = Some(probe);

        if order_dependent {
            report.stages.push(ReproStageRecord {
                stage: 3,
                name: "order_probe".to_string(),
                status: "order_dependent".to_string(),
                detail,
            });
            report.verdict = ReproVerdict::FlakeProven {
                kind: FlakeKind::Order,
            };
            report.culprit_ranges = build_python_culprit_ranges(plan, None, false);
            let order_args = probe_failing_order
                .iter()
                .map(|s| shell_quote_arg(s))
                .collect::<Vec<_>>()
                .join(" ");
            report.next_commands = vec![
                format!("{cd_prefix}rewind bisect order --victim {quoted_target} -- {order_args}"),
                format!("{cd_prefix}rewind check --seeds 200 -- {quoted_target}"),
            ];
            return finish(&report, out);
        }

        report.stages.push(ReproStageRecord {
            stage: 3,
            name: "order_probe".to_string(),
            status: if order_suspected {
                "order_suspected"
            } else {
                "not_order_dependent"
            }
            .to_string(),
            detail,
        });
    } else {
        report.stages.push(ReproStageRecord {
            stage: 3,
            name: "order_probe".to_string(),
            status: "skipped".to_string(),
            detail: if safe_prefix.is_empty() {
                "no workerPrefixTests recorded in capsule".to_string()
            } else {
                "skipped because isolated baseline did not pass".to_string()
            },
        });
    }

    if args.seeds == 0 {
        let reason = "Instrumented Python exploration was skipped (--seeds 0); run with --seeds >= 1 before ruling out flakiness.".to_string();
        report.stages.push(ReproStageRecord {
            stage: 4,
            name: "guided_search".to_string(),
            status: "skipped".to_string(),
            detail: reason.clone(),
        });
        report.verdict = ReproVerdict::Inconclusive { reason };
        report.culprit_ranges = build_python_culprit_ranges(plan, None, false);
        report.next_commands = vec![format!(
            "{cd_prefix}rewind check --seeds 200{store_flag_str} -- {quoted_target}"
        )];
        return finish(&report, out);
    }

    // Stage 4: Seeded Rewind Python schedule sweep.
    let runtime_opts = rewindpy_cli::PythonRuntimeOptions::from_env();
    let worker = rewindpy_cli::worker::PythonWorker {
        has_rewindpy: plan.has_rewindpy,
        python_exe: plan.python_exe.clone(),
        venv_dir: plan.venv_dir.clone(),
        project_root: plan.work_dir.clone(),
        pythonpath_entries: plan.pythonpath_entries.clone(),
        use_stacklets: runtime_opts.use_stacklets,
        target_bci_set: runtime_opts.target_bci_set,
        surgical: runtime_opts.surgical,
    };
    let target_kind = rewindpy_cli::project::classify_target_kind(
        rewindpy_cli::project::RunnerMode::Pytest,
        &rewindpy_cli::project::RewindPyToolConfig::default(),
        &plan.work_dir,
        &plan.target,
    );
    let preempt_on = rewindpy_cli::project::PreemptOn::SharedOp.as_str().to_string();
    let perturbations = PerturbationConfig::default();
    let inputs_hash = rewind_core::hash::hash_python_inputs_with_config(
        &plan.work_dir,
        &plan.python_version,
        &plan.target,
        super::DEFAULT_MAX_STEPS,
        super::DEFAULT_TIMEOUT_VIRTUAL_NS,
        &[target_kind.clone(), preempt_on.clone()],
        DEFAULT_VIRTUAL_CPUS,
        DEFAULT_TIMEZONE,
        DEFAULT_LOCALE,
        &perturbations,
    )
    .unwrap_or_else(|_| {
        let fallback = format!("{}\0{}\0pytest", plan.python_version, plan.target);
        format!(
            "sha256:{}",
            rewind_core::hash::sha256_hex(fallback.as_bytes())
        )
    });

    let template_req = RunRequest {
        runtime: RuntimeKind::Python,
        target: plan.target.clone(),
        mode: RunMode::Check,
        strategy: StrategyKind::Pct,
        seed: 0,
        depth: 3,
        max_steps: super::DEFAULT_MAX_STEPS,
        timeout_virtual_ns: super::DEFAULT_TIMEOUT_VIRTUAL_NS,
        debug: false,
        inputs_hash,
        runtime_version: plan.python_version.clone(),
        unmanaged_block_ms: 2000,
        target_kind,
        preempt_on,
        detect_external_io: false,
        fail_on_external_io: false,
        fault_inject: Vec::new(),
        granularity: "full".to_string(),
        virtual_cpus: DEFAULT_VIRTUAL_CPUS,
        timezone: DEFAULT_TIMEZONE.to_string(),
        locale: DEFAULT_LOCALE.to_string(),
        perturbations,
        pct_horizon: None,
        conflict_sites: Vec::new(),
        first_concurrent_step: None,
        last_concurrent_step: None,
        pass_fast: false,
        no_cache: true,
        wall_timeout_ms: wall_timeout_ms_from_env(),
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

    let seeds = args.seeds;
    let batch = execute_check_batch(&store, &worker, &template_req, seeds, args.jobs, 1)?;
    let breakdown = batch.outcome_breakdown();
    let total_schedules = batch.records.len();
    let passed = breakdown.target_pass;
    let guided_saw_pass = passed > 0;
    let failed = batch.failed_runs.len();

    let mut matching_run_ids = Vec::new();
    let mut incidental_run_ids = Vec::new();
    for rec in &batch.failed_runs {
        let matched = effective_sig
            .as_ref()
            .is_none_or(|sig| sig.matches_run(rec));
        if matched {
            matching_run_ids.push(rec.run_id.clone());
        } else {
            incidental_run_ids.push(rec.run_id.clone());
        }
    }
    if effective_sig.is_some() {
        report.signature_matched_runs += matching_run_ids.len();
        report.unmatched_failures += incidental_run_ids.len();
    }

    let guided_outcome = GuidedCheckOutcome {
        total_schedules,
        passed,
        failed,
        failing_run_ids: batch
            .failed_runs
            .iter()
            .map(|r| r.run_id.clone())
            .collect(),
        outcome_breakdown: breakdown,
        incidental_failing_run_ids: incidental_run_ids.clone(),
    };

    if batch.failed_runs.is_empty() {
        report.stages.push(ReproStageRecord {
            stage: 4,
            name: "guided_search".to_string(),
            status: "not_reproduced".to_string(),
            detail: format!(
                "Executed {total_schedules} schedule(s) (valid={}) without target failure",
                guided_outcome.outcome_breakdown.valid_runs()
            ),
        });
        report.verdict = if iso_matched_fail > 0 && guided_saw_pass {
            ReproVerdict::FlakeSuspected {
                reason: format!(
                    "Uninstrumented reruns failed with a matching failure {iso_matched_fail}/{BASELINE_RUNS} times, while instrumented schedule/perturbation variation produced {passed} passing run(s) across {seeds} schedule(s) without reproducing the failure."
                ),
            }
        } else if (partial_uninstrumented_failure || order_suspected)
            || (unpreceded_order_probe_fail && guided_saw_pass)
        {
            ReproVerdict::FlakeSuspected {
                reason: if unpreceded_order_probe_fail && !partial_uninstrumented_failure && !order_suspected {
                    format!(
                        "Stage 3 observed victim failure(s) without verified predecessor execution before the victim, while {seeds} instrumented Python schedule(s) produced {passed} passing run(s) without reproducing the failure."
                    )
                } else {
                    format!(
                        "Uninstrumented/prefix runs observed failure(s), but {seeds} instrumented Python schedule(s) did not reproduce the failure."
                    )
                },
            }
        } else if all_uninstrumented_failed {
            ReproVerdict::Inconclusive {
                reason: format!(
                    "Uninstrumented reruns failed with a matching failure {iso_matched_fail}/{BASELINE_RUNS} times, but Stage 4 executed {total_schedules} schedule(s) with 0 passing and 0 failing target runs (valid={}), so determinism vs. flakiness could not be confirmed.",
                    guided_outcome.outcome_breakdown.valid_runs()
                ),
            }
        } else {
            ReproVerdict::Inconclusive {
                reason: format!(
                    "Failure did not reproduce across {BASELINE_RUNS} isolated baseline run(s) or {total_schedules} instrumented Python schedule(s)."
                ),
            }
        };
        report.guided_outcome = Some(guided_outcome);
        report.culprit_ranges = build_python_culprit_ranges(plan, None, false);
        report.next_commands = vec![
            format!("{cd_prefix}rewind inspect why-no-repro --target {quoted_target}{store_flag_str}"),
            format!(
                "{cd_prefix}rewind check --seeds {}{store_flag_str} -- {quoted_target}",
                seeds.max(200)
            ),
        ];
        return finish(&report, out);
    }

    let Some(failing_run_id) = matching_run_ids.first().cloned() else {
        let reason = format!(
            "Capsule failure not reproduced: {} guided failure(s) did not match the expected signature ({}). Incidental failing run(s): {}",
            incidental_run_ids.len(),
            effective_sig
                .as_ref()
                .map(|s| s.describe())
                .unwrap_or_default(),
            incidental_run_ids.join(", ")
        );
        report.stages.push(ReproStageRecord {
            stage: 4,
            name: "guided_search".to_string(),
            status: "incidental_only".to_string(),
            detail: reason.clone(),
        });
        report.verdict = if (iso_matched_fail > 0 && guided_saw_pass)
            || partial_uninstrumented_failure
            || order_suspected
            || (unpreceded_order_probe_fail && guided_saw_pass)
        {
            ReproVerdict::FlakeSuspected {
                reason: format!(
                    "Uninstrumented reruns failed with a matching failure {iso_matched_fail}/{BASELINE_RUNS} times while Stage 4 observed {passed} passing schedule(s) without reproducing the capsule failure; {reason}"
                ),
            }
        } else {
            ReproVerdict::Inconclusive { reason }
        };
        report.guided_outcome = Some(guided_outcome);
        report.culprit_ranges = build_python_culprit_ranges(plan, None, false);
        report.next_commands = incidental_run_ids
            .iter()
            .flat_map(|id| {
                [
                    format!("rewind prove {id}{store_flag_str}"),
                    format!("rewind inspect where {id}{store_flag_str}"),
                ]
            })
            .chain(std::iter::once(format!(
                "{cd_prefix}rewind check --seeds {}{store_flag_str} -- {quoted_target}",
                seeds.max(200)
            )))
            .collect();
        return finish(&report, out);
    };

    report.stages.push(ReproStageRecord {
        stage: 4,
        name: "guided_search".to_string(),
        status: "reproduced".to_string(),
        detail: format!(
            "Reproduced {failed} failure(s) out of {total_schedules} Python schedule(s) ({} matching, {} incidental); primary failing_run_id={failing_run_id}",
            matching_run_ids.len(),
            incidental_run_ids.len()
        ),
    });

    // Stage 5: Causal proof.
    let failure_step = store
        .read_run_record(&failing_run_id)
        .ok()
        .and_then(|(rec, _)| rec.failure.and_then(|f| f.step));
    let events = store
        .resolve_run(&failing_run_id)
        .ok()
        .and_then(|(_, run_dir)| store.read_run_events(&run_dir).ok())
        .map(|(ev, _)| ev)
        .unwrap_or_default();
    let deciding_step = super::infer_deciding_step_from_events(&events, failure_step);
    let prove_cfg = ProveConfig {
        jobs: args.jobs,
        expected_signature: effective_sig.clone(),
        deciding_step,
        template_req: Some(template_req),
        ..Default::default()
    };
    let proof = prove_auto(&store, &worker, &failing_run_id, &prove_cfg)?;
    let (verdict, stage5_detail, allow_proven) = finalize_python_stage5_verdict(
        &proof,
        iso_pass,
        guided_saw_pass,
        passed,
        effective_sig.as_ref(),
        &failing_run_id,
    );
    report.stages.push(ReproStageRecord {
        stage: 5,
        name: "causal_proof".to_string(),
        status: proof.verdict.as_str().to_string(),
        detail: stage5_detail,
    });
    report.verdict = verdict;
    report.culprit_ranges = build_python_culprit_ranges(plan, Some(&proof), allow_proven);
    report.guided_outcome = Some(guided_outcome);
    report.failing_run_id = Some(failing_run_id.clone());
    let where_step = proof.pivot.as_ref().map(|p| p.step).or(deciding_step);
    let where_cmd = match where_step {
        Some(s) => format!("rewind inspect where {failing_run_id} --step {s}{store_flag_str}"),
        None => format!("rewind inspect where {failing_run_id}{store_flag_str}"),
    };
    report.next_commands = vec![
        where_cmd,
        format!("rewind prove {failing_run_id}{store_flag_str}"),
        format!(
            "{cd_prefix}rewind check --seeds {}{store_flag_str} -- {quoted_target}",
            seeds.max(200)
        ),
    ];
    report.proof = Some(proof);
    finish(&report, out)
}

/// Minimal POSIX-ish word splitter for `next:` strings (single/double quotes, backslash).
#[cfg(test)]
pub(crate) fn shell_split(cmd: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut chars = cmd.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                for q in chars.by_ref() {
                    if q == '\'' {
                        break;
                    }
                    cur.push(q);
                }
            }
            '"' => {
                in_word = true;
                while let Some(q) = chars.next() {
                    match q {
                        '"' => break,
                        '\\' => cur.extend(chars.next()),
                        _ => cur.push(q),
                    }
                }
            }
            '\\' => {
                in_word = true;
                cur.extend(chars.next());
            }
            c if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            c => {
                in_word = true;
                cur.push(c);
            }
        }
    }
    if in_word {
        words.push(cur);
    }
    words
}

/// Assert every `next` command parses with the real `rewind` clap definition.
#[cfg(test)]
pub(crate) fn assert_next_commands_parse(next: &[String]) {
    use clap::Parser;
    for cmd in next {
        let words = shell_split(cmd);
        let rewind_words = if words.len() >= 4 && words[0] == "cd" && words[2] == "&&" {
            &words[3..]
        } else {
            &words[..]
        };
        assert_eq!(
            rewind_words.first().map(String::as_str),
            Some("rewind"),
            "{cmd}"
        );
        if let Err(e) = crate::RewindUnifiedCli::try_parse_from(rewind_words) {
            panic!("next command does not parse: {cmd}\n{e}");
        }
        assert!(
            !cmd.contains(SYNTHETIC_TARGET),
            "next must not name {SYNTHETIC_TARGET}: {cmd}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rewind_core::capsule_v2::{
        ClockRngEntry, ClockRngKind, EntropyHeader, FailureAnchor, WireDirection, WireFrame,
        WireProtocol,
    };
    use serde_json::Value;
    use std::fs;
    use tempfile::tempdir;

    fn args(dir: &Path, target: Option<&str>) -> ReproArgs {
        use clap::Parser;
        #[derive(Parser)]
        struct W {
            #[command(flatten)]
            a: ReproArgs,
        }
        let mut argv = vec!["repro".to_string(), "--dir".into(), dir.display().to_string()];
        if let Some(t) = target {
            argv.push(format!("--target={t}"));
        }
        W::try_parse_from(argv).unwrap().a
    }

    fn write_v2(dir: &Path, target: &str) -> PathBuf {
        let cap = CapsuleV2 {
            failure_anchor: FailureAnchor {
                target_id: target.into(),
                exception_class: "java.lang.AssertionError".into(),
                message: "expected:<2000> but was:<1987>".into(),
                stack_frames: vec![
                    "org.junit.Assert.fail(Assert.java:89)".into(),
                    "com.acme.CounterTest.testIncrement(CounterTest.java:42)".into(),
                ],
                ..Default::default()
            },
            ..Default::default()
        };
        let mut cap = cap;
        cap.env_file_table.sys_props.insert("java.version".into(), "17.0.9".into());
        cap.env_file_table.sys_props.insert("os.name".into(), "Linux".into());
        let p = dir.join("v2.bin");
        fs::write(&p, cap.encode_binary()).unwrap();
        p
    }

    fn never_resolve(_: &ReproArgs, _: &str) -> Result<LocalJvmLaunch> {
        panic!("launch resolution must not run for this target")
    }

    fn diagnosis(p: PreparedCapsule) -> ReproReport {
        match p {
            PreparedCapsule::DiagnosisOnly(r) => *r,
            other => panic!("expected a diagnosis-only report, got {other:?}"),
        }
    }

    fn reason(r: &ReproReport) -> &str {
        match &r.verdict {
            ReproVerdict::Inconclusive { reason } => reason,
            other => panic!("expected inconclusive, got {other:?}"),
        }
    }

    #[test]
    fn repro_v2_unknown_target_is_diagnosis_only_with_parseable_next() {
        let tmp = tempdir().unwrap();
        let cap = write_v2(tmp.path(), "unknown_target");
        let report =
            diagnosis(prepare_with_resolver(&args(tmp.path(), None), &cap, &never_resolve).unwrap());
        assert_eq!(report.schema_version, REPRO_SCHEMA_VERSION);
        assert!(reason(&report).starts_with("diagnosis_only: missing target"), "{}", reason(&report));
        assert_eq!(report.stages[0].name, "capsule_decode");
        let sig = report.expected_signature.as_ref().expect("signature from anchor");
        assert_eq!(sig.exception_type.as_deref(), Some("java.lang.AssertionError"));
        assert_eq!(report.next_commands.len(), 1);
        assert!(report.next_commands[0].contains("--target '<pkg.Class#method>'"));
        assert_next_commands_parse(&report.next_commands);
        let json = serde_json::to_string(&report).unwrap();
        assert!(!json.contains("unknown_target --") && !json.contains("-- unknown_target"));
    }

    #[test]
    fn repro_v2_python_target_points_at_check_with_written_signature() {
        let tmp = tempdir().unwrap();
        let cap = write_v2(tmp.path(), "tests/test_counter.py::test_counter_buggy");
        let report =
            diagnosis(prepare_with_resolver(&args(tmp.path(), None), &cap, &never_resolve).unwrap());
        assert!(
            reason(&report).starts_with("diagnosis_only: missing python launch"),
            "{}",
            reason(&report)
        );
        let sig_path = tmp
            .path()
            .join(".rewind-rt/runs/imported/v2.expected-signature.json");
        assert!(sig_path.is_file());
        assert!(
            report.next_commands[0].starts_with("cd ")
                && report.next_commands[0].contains("&& rewind check --seeds 200 --signature-file "),
            "{:?}",
            report.next_commands
        );
        assert!(report.next_commands[0].ends_with("-- tests/test_counter.py::test_counter_buggy"));
        assert_next_commands_parse(&report.next_commands);
    }

    #[test]
    fn repro_v2_unresolvable_jvm_launch_and_bad_targets() {
        let tmp = tempdir().unwrap();
        let cap = write_v2(tmp.path(), "com.acme.CounterTest#testIncrement");
        let fail = |_: &ReproArgs, _: &str| -> Result<LocalJvmLaunch> { bail!("no JDK found") };
        let report =
            diagnosis(prepare_with_resolver(&args(tmp.path(), None), &cap, &fail).unwrap());
        assert!(reason(&report).starts_with("diagnosis_only: missing classpath"), "{}", reason(&report));
        assert!(reason(&report).contains("no JDK found"));
        assert_next_commands_parse(&report.next_commands);

        // Explicit --target must look like a test id, not a flag.
        let err = prepare_with_resolver(&args(tmp.path(), Some("-Xmx1g")), &cap, &never_resolve)
            .unwrap_err();
        assert!(err.to_string().contains("must not start with '-'"));
        // Gradle task paths are not runnable tests.
        let report = diagnosis(
            prepare_with_resolver(&args(tmp.path(), Some(":app:test")), &cap, &never_resolve)
                .unwrap(),
        );
        assert!(reason(&report).contains("not a JVM test id"));
        assert_next_commands_parse(&report.next_commands);
    }

    #[test]
    fn repro_v2_jvm_target_synthesizes_local_capsule_v1_launch_and_signature() {
        let tmp = tempdir().unwrap();
        let classes = tmp.path().join("classes");
        fs::create_dir_all(classes.join("com/acme")).unwrap();
        fs::write(classes.join("com/acme/CounterTest.class"), b"\xca\xfe\xba\xbe").unwrap();
        let cap_path = write_v2(tmp.path(), "unknown_target");
        let seen = std::cell::RefCell::new(String::new());
        let resolver = |a: &ReproArgs, t: &str| -> Result<LocalJvmLaunch> {
            *seen.borrow_mut() = t.to_string();
            Ok(LocalJvmLaunch {
                java_exe: PathBuf::from("/opt/jdk/bin/java"),
                classpath: vec![classes.clone()],
                jvm_args: vec!["-Drewind.gradleTask=:app:test".into(), "-Dfile.encoding=UTF-8".into()],
                work_dir: a.dir.clone(),
            })
        };
        let prepared = prepare_with_resolver(
            &args(tmp.path(), Some("com.acme.CounterTest#testIncrement")),
            &cap_path,
            &resolver,
        )
        .unwrap();
        let PreparedCapsule::Run(capsule) = prepared else {
            panic!("expected a runnable capsule");
        };
        assert_eq!(*seen.borrow(), "com.acme.CounterTest#testIncrement");
        assert_eq!(capsule.profile_tier.as_deref(), Some(IMPORTED_PROFILE_TIER));
        assert_eq!(capsule.host.os, "Linux");
        assert_eq!(capsule.host.jvm_version.as_deref(), Some("17.0.9"));
        let launch = &capsule.test_launches[0];
        assert_eq!(launch.task_path, ":app:test");
        assert_eq!(launch.executable.as_deref(), Some("/opt/jdk/bin/java"));
        assert!(launch.system_properties.is_empty() && launch.env_vars.is_empty());
        assert!(launch.jvm_args.iter().all(|a| !a.starts_with("-Drewind.")), "{:?}", launch.jvm_args);

        // Locally generated launch args must pass the capsule trust policy untouched.
        use rewind_core::capsule::trust::{
            sanitize_capsule, CapsuleTrustPolicy, TrustOptions, TrustRoots,
        };
        let policy =
            CapsuleTrustPolicy::with_roots(tmp.path(), TrustOptions::default(), TrustRoots::default());
        let trust = sanitize_capsule(&capsule, &policy).report;
        let bad_args: Vec<_> = trust
            .non_accepted()
            .filter(|d| d.field.contains("jvmArgs") || d.field.contains("classpath"))
            .collect();
        assert!(bad_args.is_empty(), "{bad_args:?}");
        assert_eq!(launch.classpath[0].path, classes.to_string_lossy());
        assert!(launch.classpath[0].sha256.is_some());

        let plan = rewind_core::repro::build_launch_plan(&capsule, &cap_path).unwrap();
        assert_eq!(plan.target, "com.acme.CounterTest#testIncrement");
        assert_eq!(plan.test_order, vec!["com.acme.CounterTest#testIncrement".to_string()]);
        assert_eq!(plan.classpath, vec![classes.to_string_lossy().into_owned()]);

        let sig = extract_expected_signature_from_capsule(&capsule).unwrap();
        assert_eq!(sig.exception_type.as_deref(), Some("java.lang.AssertionError"));
        assert_eq!(sig.stack_contains, vec!["com.acme.CounterTest.testIncrement(CounterTest.java:42)"]);
        assert_eq!(sig.assertion_contains, vec!["expected:<2000> but was:<1987>"]);
    }

    #[test]
    fn repro_v2_target_flag_rejected_for_v1_capsules_and_class_missing_is_diagnosed() {
        let tmp = tempdir().unwrap();
        let v1 = tmp.path().join("capsule-v1.json");
        fs::write(&v1, r#"{"schemaVersion":"rewind-capsule/v1","createdAt":"t","host":{"os":"linux"}}"#)
            .unwrap();
        let err = prepare_with_resolver(&args(tmp.path(), Some("a.B#c")), &v1, &never_resolve)
            .unwrap_err();
        assert!(err.to_string().contains("--target applies only"));
        assert!(matches!(
            prepare_with_resolver(&args(tmp.path(), None), &v1, &never_resolve).unwrap(),
            PreparedCapsule::Run(_)
        ));

        let cap = write_v2(tmp.path(), "com.acme.CounterTest#testIncrement");
        let empty_dir = tmp.path().join("empty");
        fs::create_dir_all(&empty_dir).unwrap();
        let resolver = |a: &ReproArgs, _: &str| -> Result<LocalJvmLaunch> {
            Ok(LocalJvmLaunch {
                java_exe: PathBuf::from("java"),
                classpath: vec![empty_dir.clone()],
                jvm_args: Vec::new(),
                work_dir: a.dir.clone(),
            })
        };
        let report = diagnosis(prepare_with_resolver(&args(tmp.path(), None), &cap, &resolver).unwrap());
        assert!(reason(&report).contains("class com.acme.CounterTest is not in the 1 classpath"));
    }

    #[test]
    fn validate_target_accepts_long_parametrized_pytest_nodeid_up_to_8192_bytes() {
        let prefix = "tests/test_big.py::test_param[";
        let suffix = "]";
        let param_len = 8192 - prefix.len() - suffix.len();
        let exact_8192 = format!("{prefix}{}{suffix}", "a".repeat(param_len));
        assert_eq!(exact_8192.len(), 8192);
        validate_target(&exact_8192).unwrap();

        let realistic_2048 = format!("{prefix}{}{suffix}", "x".repeat(2048));
        validate_target(&realistic_2048).unwrap();

        let over_cap = format!("{prefix}{}{suffix}", "b".repeat(param_len + 1));
        assert_eq!(over_cap.len(), 8193);
        let err = validate_target(&over_cap).unwrap_err();
        assert!(err.to_string().contains("8192"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn prepare_v2_returns_python_replay_when_local_test_file_and_python_exist() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempdir().unwrap();
        fs::write(tmp.path().join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        let venv_bin = tmp.path().join(".venv/bin");
        fs::create_dir_all(&venv_bin).unwrap();
        let py = venv_bin.join("python");
        fs::write(&py, "#!/bin/sh\necho '3.12.1'\necho '0'\n").unwrap();
        fs::set_permissions(&py, fs::Permissions::from_mode(0o755)).unwrap();

        let tests_dir = tmp.path().join("tests");
        fs::create_dir_all(&tests_dir).unwrap();
        fs::write(tests_dir.join("test_flake.py"), "def test_race():\n    assert True\n").unwrap();

        let mut cap = CapsuleV2 {
            failure_anchor: FailureAnchor {
                target_id: "tests/test_flake.py::test_race".into(),
                exception_class: "AssertionError".into(),
                message: "boom".into(),
                stack_frames: vec!["tests/test_flake.py:12".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        cap.env_file_table
            .sys_props
            .insert("python.version".into(), "3.12.1".into());
        cap.env_file_table
            .sys_props
            .insert("sys.platform".into(), "linux".into());
        cap.env_file_table
            .worker_prefix_tests
            .push("tests/test_flake.py::test_setup".into());
        let cap_path = tmp.path().join("capsule-v2.bin");
        fs::write(&cap_path, cap.encode_binary()).unwrap();

        let prepared =
            prepare_with_resolver(&args(tmp.path(), None), &cap_path, &never_resolve).unwrap();
        let PreparedCapsule::PythonReplay(plan) = prepared else {
            panic!("expected PreparedCapsule::PythonReplay, got {prepared:?}");
        };
        assert_eq!(plan.target, "tests/test_flake.py::test_race");
        assert_eq!(plan.python_version, "3.12.1");
        assert_eq!(
            plan.worker_prefix_tests,
            vec!["tests/test_flake.py::test_setup".to_string()]
        );
        assert!(plan.work_dir.join("tests/test_flake.py").is_file());
        assert_eq!(
            plan.capsule_signature
                .as_ref()
                .and_then(|s| s.exception_type.as_deref()),
            Some("AssertionError")
        );
    }

    #[test]
    fn diagnosis_next_includes_dir_for_python_targets() {
        let dir = Path::new("sub/py-proj");
        let cap = Path::new("sub/py-proj/capsule-v2.bin");
        let sig = Path::new("sub/py-proj/.rewind-rt/runs/imported/v2.expected-signature.json");
        let next = diagnosis_next(
            cap,
            dir,
            Some("tests/test_x.py::test_y"),
            &Missing::PythonLaunch("missing pytest".into()),
            Some(sig),
            None,
        );
        assert_eq!(next.len(), 2);
        assert!(next[0].starts_with("cd sub/py-proj && rewind check --seeds 200 --signature-file .rewind-rt/runs/imported/v2.expected-signature.json -- tests/test_x.py::test_y"), "{next:?}");
        assert!(next[1].starts_with("cd sub/py-proj && rewind inspect why-no-repro --target tests/test_x.py::test_y --capsule capsule-v2.bin"), "{next:?}");
        assert_next_commands_parse(&next);

        let local_next = diagnosis_next(
            Path::new("capsule-v2.bin"),
            Path::new("."),
            Some("tests/test_x.py::test_y"),
            &Missing::PythonLaunch("missing pytest".into()),
            None,
            None,
        );
        assert!(local_next[0].starts_with("rewind check --seeds 200"), "{local_next:?}");
        assert_next_commands_parse(&local_next);
    }

    #[test]
    fn synthesize_capsule_v1_maps_python_version_and_sys_platform() {
        let mut cap = CapsuleV2::default();
        cap.env_file_table
            .sys_props
            .insert("python.version".into(), "3.12.4".into());
        cap.env_file_table
            .sys_props
            .insert("sys.platform".into(), "darwin".into());
        let v1 = synthesize_capsule_v1(
            &cap,
            "tests/test_a.py::test_b",
            None,
            "2026-12-13T00:00:00Z".into(),
        );
        assert_eq!(v1.host.os, "darwin");
        assert_eq!(v1.host.jvm_version.as_deref(), Some("3.12.4"));
    }

    #[test]
    fn jvm_v2_context_extracts_slabs_1_to_4_and_site_intern_table_with_strict_allowlist() {
        let tmp = tempdir().unwrap();
        let classes = tmp.path().join("classes");
        fs::create_dir_all(classes.join("com/acme")).unwrap();
        fs::write(classes.join("com/acme/CounterTest.class"), b"\xca\xfe\xba\xbe").unwrap();

        let mut cap = CapsuleV2 {
            sync_ring: vec![
                // Site 10: single thread, 3 ops
                SyncRingEntry {
                    thread_id: 1,
                    lamport_clock: 1,
                    op_kind: SyncOpKind::Lock,
                    resource_id: 0x1111,
                    site_id: 10,
                },
                SyncRingEntry {
                    thread_id: 1,
                    lamport_clock: 2,
                    op_kind: SyncOpKind::VolatileRead,
                    resource_id: 0x1111,
                    site_id: 10,
                },
                SyncRingEntry {
                    thread_id: 1,
                    lamport_clock: 3,
                    op_kind: SyncOpKind::Unlock,
                    resource_id: 0x1111,
                    site_id: 10,
                },
                // Site 20: cross-thread contended (T1 & T2), 2 ops -> must rank first!
                SyncRingEntry {
                    thread_id: 1,
                    lamport_clock: 4,
                    op_kind: SyncOpKind::Lock,
                    resource_id: 0xCAFE_BABE,
                    site_id: 20,
                },
                SyncRingEntry {
                    thread_id: 2,
                    lamport_clock: 5,
                    op_kind: SyncOpKind::Lock,
                    resource_id: 0xCAFE_BABE,
                    site_id: 20,
                },
                // Site 99: unresolved in site_table -> excluded from resolved_site_anchors
                SyncRingEntry {
                    thread_id: 2,
                    lamport_clock: 6,
                    op_kind: SyncOpKind::Await,
                    resource_id: 0xDEAD,
                    site_id: 99,
                },
            ],
            entropy_header: EntropyHeader {
                master_entropy_seed: 4242,
                salt32l: Some(987_654_321),
                python_hash_seed: None,
                virtual_clock_epoch_ns: 1_700_000_000_000_000_000,
                timezone: "America/New_York".into(),
                locale: "tr-TR".into(),
            },
            clock_rng_entries: vec![ClockRngEntry {
                seq: 1,
                thread_id: 1,
                kind: ClockRngKind::SystemClock,
                site_id: 30,
                value_u64: 123,
                value_i64: 456,
            }],
            wire_frames: vec![
                WireFrame {
                    conn_id: 1,
                    protocol: WireProtocol::Http,
                    direction: WireDirection::Outbound,
                    seq: 1,
                    payload_bytes: b"GET /health HTTP/1.1\r\n\r\n".to_vec(),
                },
                WireFrame {
                    conn_id: 1,
                    protocol: WireProtocol::Http,
                    direction: WireDirection::Inbound,
                    seq: 2,
                    payload_bytes: b"HTTP/1.1 200 OK\r\n\r\n".to_vec(),
                },
            ],
            failure_anchor: FailureAnchor {
                target_id: "com.acme.CounterTest#testRace".into(),
                exception_class: "java.lang.AssertionError".into(),
                message: "race detected".into(),
                stack_frames: vec!["com.acme.CounterTest.testRace(CounterTest.java:42)".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        // Slab 4 safe + unsafe + redacted sys_props
        cap.env_file_table
            .sys_props
            .insert("file.encoding".into(), "UTF-8".into());
        cap.env_file_table
            .sys_props
            .insert("java.awt.headless".into(), "true".into());
        cap.env_file_table.sys_props.insert(
            "java.util.concurrent.ForkJoinPool.common.parallelism".into(),
            "4".into(),
        );
        cap.env_file_table
            .sys_props
            .insert("java.library.path".into(), "/evil".into());
        cap.env_file_table
            .sys_props
            .insert("java.security.policy".into(), "/evil.policy".into());
        cap.env_file_table
            .sys_props
            .insert("javax.net.ssl.trustStore".into(), "/evil.jks".into());
        cap.env_file_table
            .sys_props
            .insert("rewind.agentJar".into(), "/evil.jar".into());
        cap.env_file_table
            .sys_props
            .insert("user.variant".into(), "[REDACTED]".into());
        cap.env_file_table
            .sys_props
            .insert("sun.jnu.encoding".into(), "bad whitespace".into());

        // Slab 4 safe + unsafe + redacted env_vars
        cap.env_file_table
            .env_vars
            .insert("TZ".into(), "Europe/Berlin".into());
        cap.env_file_table
            .env_vars
            .insert("LC_TIME".into(), "C".into());
        cap.env_file_table
            .env_vars
            .insert("API_TOKEN".into(), "[REDACTED]".into());
        cap.env_file_table
            .env_vars
            .insert("LD_PRELOAD".into(), "/evil.so".into());
        cap.env_file_table
            .env_vars
            .insert("LANG".into(), "[REDACTED:locale]".into());

        // Slab 6 SiteInternTable
        cap.site_table
            .insert(10, "com.acme.Cache#get:31@8".into());
        cap.site_table
            .insert(20, "com.acme.Counter#inc:42@15".into());
        cap.site_table
            .insert(30, "com.acme.Clock#now:12@4".into());
        cap.site_table
            .insert(40, "com.acme.Idle#noop:5@0".into());

        let ctx = extract_jvm_v2_repro_context(&cap);
        assert_eq!(ctx.timezone.as_deref(), Some("America/New_York"));
        assert_eq!(ctx.locale.as_deref(), Some("tr-TR"));
        assert_eq!(ctx.virtual_clock_epoch_ns, Some(1_700_000_000_000_000_000));
        assert_eq!(ctx.salt32l, Some(987_654_321));
        assert_eq!(ctx.master_entropy_seed, Some(4242));
        assert_eq!(ctx.wire_frame_count, 2);
        assert_eq!(ctx.sync_event_count, 6);

        // Allowlisted sys_props include safe Slab 4 + Slab 2 defaults; dangerous/redacted dropped.
        assert_eq!(
            ctx.allowlisted_sys_props.get("file.encoding").map(String::as_str),
            Some("UTF-8")
        );
        assert_eq!(
            ctx.allowlisted_sys_props.get("java.awt.headless").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            ctx.allowlisted_sys_props
                .get("java.util.concurrent.ForkJoinPool.common.parallelism")
                .map(String::as_str),
            Some("4")
        );
        assert_eq!(
            ctx.allowlisted_sys_props.get("user.timezone").map(String::as_str),
            Some("America/New_York")
        );
        assert_eq!(
            ctx.allowlisted_sys_props.get("user.language").map(String::as_str),
            Some("tr")
        );
        assert_eq!(
            ctx.allowlisted_sys_props.get("user.country").map(String::as_str),
            Some("TR")
        );
        for forbidden in [
            "java.library.path",
            "java.security.policy",
            "javax.net.ssl.trustStore",
            "rewind.agentJar",
            "user.variant",
            "sun.jnu.encoding",
        ] {
            assert!(
                !ctx.allowlisted_sys_props.contains_key(forbidden),
                "forbidden property {forbidden} must not pass allowlist"
            );
        }

        // Allowlisted env_vars preserve explicit Slab 4 TZ, drop redacted LANG so Slab 2 fills it,
        // and drop non-allowlisted / redacted keys.
        assert_eq!(
            ctx.allowlisted_env_vars.get("TZ").map(String::as_str),
            Some("Europe/Berlin")
        );
        assert_eq!(
            ctx.allowlisted_env_vars.get("LC_TIME").map(String::as_str),
            Some("C")
        );
        assert_eq!(
            ctx.allowlisted_env_vars.get("LANG").map(String::as_str),
            Some("tr-TR")
        );
        assert_eq!(
            ctx.allowlisted_env_vars.get("REWIND_SALT32L").map(String::as_str),
            Some("987654321")
        );
        assert!(!ctx.allowlisted_env_vars.contains_key("API_TOKEN"));
        assert!(!ctx.allowlisted_env_vars.contains_key("LD_PRELOAD"));

        // Contended cross-thread site (site_id=20) must rank first, ahead of single-thread site_id=10.
        assert_eq!(
            ctx.resolved_site_anchors,
            vec![
                ResolvedSiteAnchor {
                    site_id: 20,
                    symbol: "com.acme.Counter#inc:42@15".into(),
                    op_count: 2,
                    thread_count: 2,
                },
                ResolvedSiteAnchor {
                    site_id: 10,
                    symbol: "com.acme.Cache#get:31@8".into(),
                    op_count: 3,
                    thread_count: 1,
                },
                ResolvedSiteAnchor {
                    site_id: 30,
                    symbol: "com.acme.Clock#now:12@4".into(),
                    op_count: 1,
                    thread_count: 1,
                },
                ResolvedSiteAnchor {
                    site_id: 40,
                    symbol: "com.acme.Idle#noop:5@0".into(),
                    op_count: 0,
                    thread_count: 0,
                },
            ]
        );

        // Synthesized CapsuleV1 populates system_properties and env_vars cleanly and passes trust policy.
        let launch = LocalJvmLaunch {
            java_exe: PathBuf::from("/opt/jdk/bin/java"),
            classpath: vec![classes],
            jvm_args: Vec::new(),
            work_dir: tmp.path().to_path_buf(),
        };
        let v1 = synthesize_capsule_v1(
            &cap,
            "com.acme.CounterTest#testRace",
            Some(&launch),
            "2026-12-13T00:00:00Z".into(),
        );
        assert_eq!(v1.test_launches[0].system_properties, ctx.allowlisted_sys_props);
        assert_eq!(v1.test_launches[0].env_vars, ctx.allowlisted_env_vars);

        use rewind_core::capsule::trust::{
            sanitize_capsule, CapsuleTrustPolicy, TrustOptions, TrustRoots,
        };
        let policy = CapsuleTrustPolicy::with_roots(
            tmp.path(),
            TrustOptions::default(),
            TrustRoots::default(),
        );
        let sanitized = sanitize_capsule(&v1, &policy);
        let rejected_props: Vec<_> = sanitized
            .report
            .non_accepted()
            .filter(|d| d.field.contains("systemProperties"))
            .collect();
        assert!(rejected_props.is_empty(), "{rejected_props:?}");
        assert_eq!(
            sanitized.capsule.test_launches[0].system_properties,
            ctx.allowlisted_sys_props
        );
    }

    #[test]
    fn jvm_v2_prepare_writes_sync_sketch_with_resolved_site_anchors_and_check_hints() {
        let tmp = tempdir().unwrap();
        let classes = tmp.path().join("classes");
        fs::create_dir_all(classes.join("com/acme")).unwrap();
        fs::write(classes.join("com/acme/CounterTest.class"), b"\xca\xfe\xba\xbe").unwrap();

        let mut cap = CapsuleV2 {
            sync_ring: vec![
                // Deliberately out of lamport_clock order to verify deterministic sorting.
                SyncRingEntry {
                    thread_id: 2,
                    lamport_clock: 20,
                    op_kind: SyncOpKind::Unlock,
                    resource_id: 0x1234,
                    site_id: 2,
                },
                SyncRingEntry {
                    thread_id: 1,
                    lamport_clock: 10,
                    op_kind: SyncOpKind::Lock,
                    resource_id: 0x1234,
                    site_id: 1,
                },
                SyncRingEntry {
                    thread_id: 1,
                    lamport_clock: 30,
                    op_kind: SyncOpKind::TaskSubmit,
                    resource_id: 0x5678,
                    site_id: 3,
                },
                SyncRingEntry {
                    thread_id: 2,
                    lamport_clock: 40,
                    op_kind: SyncOpKind::TaskRun,
                    resource_id: 0x5678,
                    site_id: 3,
                },
            ],
            entropy_header: EntropyHeader {
                master_entropy_seed: 777,
                salt32l: Some(-77),
                python_hash_seed: None,
                virtual_clock_epoch_ns: 1_700_000_000_000_000_000,
                timezone: "America/New_York".into(),
                locale: "tr-TR".into(),
            },
            failure_anchor: FailureAnchor {
                target_id: "com.acme.CounterTest#testRace".into(),
                exception_class: "java.lang.AssertionError".into(),
                message: "expected:<2> but was:<1>".into(),
                stack_frames: vec!["com.acme.CounterTest.testRace(CounterTest.java:42)".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        cap.env_file_table
            .sys_props
            .insert("file.encoding".into(), "UTF-8".into());
        cap.env_file_table
            .sys_props
            .insert("java.library.path".into(), "/blocked".into());
        cap.site_table
            .insert(1, "com.acme.Counter#inc:18@6".into());
        cap.site_table
            .insert(2, "com.acme.Counter#inc:22@14".into());
        cap.site_table
            .insert(3, "com.acme.Pool#submit:50@3".into());

        let cap_path = tmp.path().join("race-v2.bin");
        fs::write(&cap_path, cap.encode_binary()).unwrap();

        let resolver = |a: &ReproArgs, _: &str| -> Result<LocalJvmLaunch> {
            Ok(LocalJvmLaunch {
                java_exe: PathBuf::from("/opt/jdk/bin/java"),
                classpath: vec![classes.clone()],
                jvm_args: Vec::new(),
                work_dir: a.dir.clone(),
            })
        };
        let prepared = prepare_with_resolver(&args(tmp.path(), None), &cap_path, &resolver).unwrap();
        let PreparedCapsule::Run(capsule) = prepared else {
            panic!("expected PreparedCapsule::Run");
        };

        let launch = &capsule.test_launches[0];
        assert_eq!(
            launch.system_properties.get("user.timezone").map(String::as_str),
            Some("America/New_York")
        );
        assert_eq!(
            launch.system_properties.get("user.language").map(String::as_str),
            Some("tr")
        );
        assert_eq!(
            launch.system_properties.get("user.country").map(String::as_str),
            Some("TR")
        );
        assert_eq!(
            launch.system_properties.get("file.encoding").map(String::as_str),
            Some("UTF-8")
        );
        assert!(!launch.system_properties.contains_key("java.library.path"));

        assert_eq!(
            launch.env_vars.get("TZ").map(String::as_str),
            Some("America/New_York")
        );
        assert_eq!(
            launch.env_vars.get("LANG").map(String::as_str),
            Some("tr-TR")
        );
        assert_eq!(
            launch.env_vars.get("REWIND_SALT32L").map(String::as_str),
            Some("-77")
        );

        let sketch_path_str = capsule
            .tier2_sketch_path
            .as_deref()
            .expect("tier2_sketch_path written for Slab 1 sync_ring");
        let sketch = SyncSketchV1::read_from_file(Path::new(sketch_path_str)).unwrap();
        assert_eq!(sketch.schema_version, SYNC_SKETCH_SCHEMA_VERSION);
        assert_eq!(sketch.target.as_deref(), Some("com.acme.CounterTest#testRace"));
        assert_eq!(sketch.failure_seq, Some(4));
        assert_eq!(sketch.window_size, Some(4));
        assert_eq!(sketch.events.len(), 4);
        assert_eq!(sketch.events[0].seq, 1);
        assert_eq!(sketch.events[0].logical_clock, 10);
        assert_eq!(sketch.events[0].tid, "T1");
        assert_eq!(sketch.events[0].kind, SyncSketchEventKind::LockAcquire);
        assert_eq!(
            sketch.events[0].resource.as_deref(),
            Some("res:0x0000000000001234")
        );
        assert_eq!(
            sketch.events[0].loc.as_deref(),
            Some("com.acme.Counter#inc:18@6")
        );
        assert_eq!(sketch.events[1].seq, 2);
        assert_eq!(sketch.events[1].logical_clock, 20);
        assert_eq!(sketch.events[1].tid, "T2");
        assert_eq!(sketch.events[1].kind, SyncSketchEventKind::LockRelease);
        assert_eq!(
            sketch.events[1].loc.as_deref(),
            Some("com.acme.Counter#inc:22@14")
        );
        assert_eq!(sketch.events[2].kind, SyncSketchEventKind::ExecutorEnqueue);
        assert_eq!(
            sketch.events[2].loc.as_deref(),
            Some("com.acme.Pool#submit:50@3")
        );
        assert_eq!(sketch.events[3].kind, SyncSketchEventKind::ExecutorDequeue);
        assert_eq!(
            sketch.events[3].loc.as_deref(),
            Some("com.acme.Pool#submit:50@3")
        );

        // Trust policy must accept both the allowlisted system properties and the imported sync sketch.
        use rewind_core::capsule::trust::{
            sanitize_capsule, CapsuleTrustPolicy, TrustOptions, TrustRoots,
        };
        let policy = CapsuleTrustPolicy::with_roots(
            tmp.path(),
            TrustOptions::default(),
            TrustRoots::default(),
        );
        let sanitized = sanitize_capsule(&capsule, &policy);
        assert!(
            sanitized.capsule.tier2_sketch_path.is_some(),
            "imported sync sketch under workspace store must pass trust policy: {:?}",
            sanitized.report.decisions
        );

        // DiagnosisOnly path carries Stage 0 slab/anchor summary and parseable Slab 2 check hints.
        let fail_resolver =
            |_: &ReproArgs, _: &str| -> Result<LocalJvmLaunch> { bail!("no compiled classes") };
        let report =
            diagnosis(prepare_with_resolver(&args(tmp.path(), None), &cap_path, &fail_resolver).unwrap());
        assert_eq!(report.stages[0].name, "capsule_decode");
        assert!(
            report.stages[0].detail.contains("syncEvents=4")
                && report.stages[0].detail.contains("siteAnchors=3")
                && report.stages[0].detail.contains("com.acme.Pool#submit:50@3")
                && report.stages[0].detail.contains("tz=America/New_York")
                && report.stages[0].detail.contains("locale=tr-TR")
                && report.stages[0].detail.contains("seed=777"),
            "unexpected stage 0 detail: {}",
            report.stages[0].detail
        );
        let check_cmd = report
            .next_commands
            .iter()
            .find(|c| c.contains("rewind check"))
            .expect("rewind check command in diagnosis next_commands");
        assert!(
            check_cmd.contains("--seed 777")
                && check_cmd.contains("-Duser.timezone=America/New_York")
                && check_cmd.contains("-Duser.language=tr")
                && check_cmd.contains("-Duser.country=TR"),
            "unexpected check command: {check_cmd}"
        );
        assert_next_commands_parse(&report.next_commands);
    }

    #[test]
    fn synthesize_sync_sketch_and_check_args_empty_for_default_v2() {
        let cap = CapsuleV2::default();
        assert!(synthesize_sync_sketch_from_v2(&cap, "com.acme.FooTest#bar").is_none());
        let ctx = extract_jvm_v2_repro_context(&cap);
        assert!(build_jvm_v2_check_args(&ctx).is_empty());
        assert!(ctx.resolved_site_anchors.is_empty());
        assert!(ctx.allowlisted_sys_props.is_empty());
        assert!(ctx.allowlisted_env_vars.is_empty());
    }

    fn make_python_repro_plan(
        work_dir: &Path,
        python_exe: &Path,
        target: &str,
        prefix_tests: Vec<&str>,
        exc_class: &str,
        msg: &str,
    ) -> PythonReproPlan {
        let (file_part, func_part) = target.split_once("::").unwrap_or((target, ""));
        let stack_frame = if func_part.is_empty() {
            format!("{file_part}:12")
        } else {
            format!("{file_part}:12:{func_part}")
        };
        let cap = CapsuleV2 {
            failure_anchor: FailureAnchor {
                target_id: target.to_string(),
                exception_class: exc_class.to_string(),
                message: msg.to_string(),
                stack_frames: vec![stack_frame],
                ..Default::default()
            },
            ..Default::default()
        };
        let capsule_signature = extract_expected_signature_from_capsule(&synthesize_capsule_v1(
            &cap,
            target,
            None,
            String::new(),
        ));
        PythonReproPlan {
            capsule: cap,
            target: target.to_string(),
            work_dir: work_dir.to_path_buf(),
            python_exe: python_exe.to_path_buf(),
            venv_dir: None,
            python_version: "3.12.0".to_string(),
            has_rewindpy: false,
            pythonpath_entries: Vec::new(),
            worker_prefix_tests: prefix_tests.into_iter().map(str::to_string).collect(),
            capsule_signature,
        }
    }

    #[cfg(unix)]
    #[test]
    fn rt02_junitxml_and_stdout_attribution_isolate_predecessor_failures() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempdir().unwrap();
        let proj = tmp.path().join("proj");
        fs::create_dir_all(proj.join("tests")).unwrap();
        fs::write(proj.join("tests/test_order.py"), "def test_pred(): pass\ndef test_victim(): pass\n").unwrap();

        let fake_py = tmp.path().join("fake_py.sh");
        let argv_log = tmp.path().join("argv.log");
        // Mode switch via FAKE_MODE env:
        // - junit_pred_fail_victim_pass: writes JUnit XML with pred failed & victim passed
        // - junit_pred_fail_victim_skipped: writes JUnit XML with pred failed & victim skipped
        // - stdout_pred_fail_only: no junitxml created, writes FAILED pred line on stdout
        // - unattributed_fail: no junitxml and no FAILED <nodeid> line
        fs::write(
            &fake_py,
            format!(
                r#"#!/bin/sh
printf '%s\n' "$@" >> "{log}"
printf -- '---\n' >> "{log}"
junit=""
for a in "$@"; do
  case "$a" in
    --junitxml=*) junit="${{a#--junitxml=}}" ;;
  esac
done
case "$FAKE_MODE" in
  junit_pred_fail_victim_pass)
    cat > "$junit" <<'XML'
<testsuite tests="2" failures="1">
  <testcase classname="tests.test_order" name="test_pred" time="0.01">
    <failure message="AssertionError: expected 2">E   AssertionError: expected 2</failure>
  </testcase>
  <testcase classname="tests.test_order" name="test_victim" time="0.01"/>
</testsuite>
XML
    exit 1
    ;;
  junit_pred_fail_victim_skipped)
    cat > "$junit" <<'XML'
<testsuite tests="2" failures="1" skipped="1">
  <testcase classname="tests.test_order" name="test_pred" time="0.01">
    <failure message="AssertionError: expected 2">E   AssertionError: expected 2</failure>
  </testcase>
  <testcase classname="tests.test_order" name="test_victim" time="0.00">
    <skipped/>
  </testcase>
</testsuite>
XML
    exit 1
    ;;
  stdout_pred_fail_only)
    echo "FAILED tests/test_order.py::test_pred - AssertionError: expected 2"
    exit 1
    ;;
  unattributed_fail)
    echo "E   AssertionError: expected 2"
    exit 1
    ;;
esac
exit 0
"#,
                log = argv_log.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&fake_py, fs::Permissions::from_mode(0o755)).unwrap();

        let plan = make_python_repro_plan(
            &proj,
            &fake_py,
            "tests/test_order.py::test_victim",
            vec!["tests/test_order.py::test_pred"],
            "AssertionError",
            "expected 2",
        );
        let sig = plan.capsule_signature.as_ref();

        // 1. Predecessor failed with the SAME AssertionError while victim passed via --junitxml.
        let prev = env::var_os("FAKE_MODE");
        env::set_var("FAKE_MODE", "junit_pred_fail_victim_pass");
        let res = run_python_pytest_uninstrumented(
            &plan,
            &[
                "tests/test_order.py::test_pred",
                "tests/test_order.py::test_victim",
            ],
        )
        .unwrap();
        assert_eq!(res.failed_tests.len(), 1);
        assert_eq!(res.failed_tests[0].test_id, "tests/test_order.py::test_pred");
        assert_eq!(res.passed_tests, vec!["tests/test_order.py::test_victim"]);
        assert_eq!(
            classify_python_victim_outcome(&res, &plan.target, sig),
            VictimOutcome::Passed
        );
        let argv_text = fs::read_to_string(&argv_log).unwrap();
        assert!(argv_text.contains("--junitxml="), "{argv_text}");

        // 2. Predecessor failed and victim was skipped -> NotEntered.
        env::set_var("FAKE_MODE", "junit_pred_fail_victim_skipped");
        let res_skip = run_python_pytest_uninstrumented(
            &plan,
            &[
                "tests/test_order.py::test_pred",
                "tests/test_order.py::test_victim",
            ],
        )
        .unwrap();
        assert_eq!(
            res_skip.failed_tests[0].test_id,
            "tests/test_order.py::test_pred"
        );
        assert!(res_skip.passed_tests.is_empty());
        assert_eq!(
            classify_python_victim_outcome(&res_skip, &plan.target, sig),
            VictimOutcome::NotEntered
        );

        // 3. Fallback strict stdout FAILED <nodeid> line without JUnit XML.
        env::set_var("FAKE_MODE", "stdout_pred_fail_only");
        let res_stdout = run_python_pytest_uninstrumented(
            &plan,
            &[
                "tests/test_order.py::test_pred",
                "tests/test_order.py::test_victim",
            ],
        )
        .unwrap();
        assert_eq!(
            res_stdout.failed_tests[0].test_id,
            "tests/test_order.py::test_pred"
        );
        assert_eq!(
            classify_python_victim_outcome(&res_stdout, &plan.target, sig),
            VictimOutcome::NotEntered
        );

        // 4. Unattributed failure NEVER blindly assigns `&plan.target`; multi-test run -> NotEntered.
        env::set_var("FAKE_MODE", "unattributed_fail");
        let res_unattr = run_python_pytest_uninstrumented(
            &plan,
            &[
                "tests/test_order.py::test_pred",
                "tests/test_order.py::test_victim",
            ],
        )
        .unwrap();
        assert_eq!(res_unattr.failed_tests.len(), 1);
        assert_eq!(res_unattr.failed_tests[0].test_id, "");
        assert_eq!(
            classify_python_victim_outcome(&res_unattr, &plan.target, sig),
            VictimOutcome::NotEntered
        );

        match prev {
            Some(v) => env::set_var("FAKE_MODE", v),
            None => env::remove_var("FAKE_MODE"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn rt02_order_probe_requires_victim_failure_not_predecessor_failure() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempdir().unwrap();
        let proj = tmp.path().join("proj");
        fs::create_dir_all(proj.join("tests")).unwrap();
        fs::write(proj.join("tests/test_order.py"), "").unwrap();
        let store_dir = tmp.path().join("store");

        let fake_py = tmp.path().join("fake_py.sh");
        // Isolated pytest [victim] passes; multi-test order probe [pred, victim] fails pred (with
        // matching AssertionError) while victim passes! rewindpy.worker always passes.
        fs::write(
            &fake_py,
            r#"#!/bin/sh
if [ "$2" = "pytest" ]; then
  junit=""
  count=0
  has_pred=0
  for a in "$@"; do
    case "$a" in
      --junitxml=*) junit="${a#--junitxml=}" ;;
      *test_pred*) has_pred=1 ;;
    esac
  done
  if [ "$has_pred" = "1" ]; then
    cat > "$junit" <<'XML'
<testsuite tests="2" failures="1">
  <testcase classname="tests.test_order" name="test_pred" time="0.01">
    <failure type="AssertionError" message="expected 2">E   AssertionError: expected 2</failure>
  </testcase>
  <testcase classname="tests.test_order" name="test_victim" time="0.01"/>
</testsuite>
XML
    echo "FAILED tests/test_order.py::test_pred - AssertionError: expected 2"
    exit 1
  else
    cat > "$junit" <<'XML'
<testsuite tests="1" failures="0">
  <testcase classname="tests.test_order" name="test_victim" time="0.01"/>
</testsuite>
XML
    exit 0
  fi
fi

# rewindpy.worker -> valid pass
exec /usr/bin/python3 -c '
import json, os
with open(os.environ["REWIND_CONFIG"]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
with open(os.path.join(run_dir, "events.jsonl"), "w") as f:
    f.write(json.dumps({"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}) + "\n")
with open(os.path.join(run_dir, ".worker_result.json"), "w") as f:
    json.dump({"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":1000,"targetReached":True,"validCompletion":True,"replayable":True,"failure":None}, f)
'
"#,
        )
        .unwrap();
        fs::set_permissions(&fake_py, fs::Permissions::from_mode(0o755)).unwrap();

        let cap_path = proj.join("cap.bin");
        fs::write(&cap_path, b"dummy").unwrap();
        let plan = make_python_repro_plan(
            &proj,
            &fake_py,
            "tests/test_order.py::test_victim",
            vec!["tests/test_order.py::test_pred"],
            "AssertionError",
            "expected 2",
        );

        let mut a = args(&proj, None);
        a.seeds = 2;
        a.store = Some(store_dir);
        a.json = true;

        let mut out = Vec::new();
        let _code = run_python_v2_repro_to(&a, &cap_path, &plan, None, &mut out).unwrap();
        let rep: Value = serde_json::from_slice(&out).unwrap();
        assert_ne!(
            rep["verdict"]["verdict"], "flake_proven",
            "predecessor-only failure must never prove order dependence for victim: {rep}"
        );
        assert_eq!(rep["orderProbe"]["orderDependent"], false, "{rep}");
        assert_eq!(rep["orderProbe"]["shuffledFailures"], 0, "{rep}");
        assert_eq!(rep["orderProbe"]["shuffledPasses"], 2, "{rep}");
    }

    #[cfg(unix)]
    #[test]
    fn rt08_all_failing_baseline_continues_to_instrumented_exploration_and_proves_flake() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempdir().unwrap();
        let proj = tmp.path().join("proj");
        fs::create_dir_all(proj.join("tests")).unwrap();
        fs::write(proj.join("tests/test_race.py"), "").unwrap();
        let store_dir = tmp.path().join("store");

        let fake_py = tmp.path().join("fake_py.sh");
        // Isolated uninstrumented pytest fails 2/2 times with AssertionError: race lost!
        // Instrumented worker fails on seed 0 (or unless forcedStep=3 & forcedTid=1), passes on seeds >= 1!
        fs::write(
            &fake_py,
            r#"#!/bin/sh
if [ "$2" = "pytest" ]; then
  junit=""
  for a in "$@"; do
    case "$a" in
      --junitxml=*) junit="${a#--junitxml=}" ;;
    esac
  done
  cat > "$junit" <<'XML'
<testsuite tests="1" failures="1">
  <testcase classname="tests.test_race" name="test_race" time="0.01">
    <failure type="AssertionError" message="race lost">tests/test_race.py:12: in test_race
E   AssertionError: race lost</failure>
  </testcase>
</testsuite>
XML
  echo "FAILED tests/test_race.py::test_race - AssertionError: race lost"
  exit 1
fi

exec /usr/bin/python3 -c '
import json, os
with open(os.environ["REWIND_CONFIG"]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
mode = cfg["mode"]
seed = int(cfg.get("seed", 0))
forced_step = cfg.get("forcedStep")
forced_tid = cfg.get("forcedTid")

def emit(events):
    with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
        for ev in events:
            out.write(json.dumps(ev, separators=(",", ":")) + "\n")

def write_sched(tids):
    data = bytearray(b"RWND")
    data += (1).to_bytes(2, "little")
    data += (0).to_bytes(2, "little")
    data += seed.to_bytes(8, "little")
    for tid in tids:
        data.append(tid & 0x7F)
        data.append(0)
    with open(os.path.join(run_dir, "schedule.bin"), "wb") as f:
        f.write(data)

if mode == "replay":
    with open(cfg["parentEventsPath"], "r") as pf:
        lines = [json.loads(line) for line in pf if line.strip()]
    has_fail = any(ev.get("detail") == "wrong" for ev in lines)
    emit(lines)
    status = "fail" if has_fail else "pass"
    res = {
        "status": status,
        "exitCode": 1 if has_fail else 0,
        "steps": len(lines) - 1,
        "virtualTimeNs": 4000,
        "targetReached": True,
        "validCompletion": True,
        "replayable": True,
        "failure": {"kind": "assertion", "message": "AssertionError: race lost", "step": 4,
                    "location": {"file": "tests/test_race.py", "line": 12, "function": "test_race"}} if has_fail else None,
    }
else:
    if mode == "fork":
        chose_t1 = (forced_step == 3 and forced_tid == 1)
    else:
        chose_t1 = (seed != 0)
    passed = chose_t1
    events = [
        {"step": 0, "t": 0, "tid": "T0", "kind": "RUN_START", "op": "start", "loc": "", "res": "", "detail": f"seed={seed}"},
        {"step": 1, "t": 1000, "tid": "T0", "kind": "THREAD_CREATE", "op": "thread.start", "loc": "tests/test_race.py:5", "res": "T1", "detail": ""},
        {"step": 2, "t": 2000, "tid": "T0", "kind": "STEP", "op": "prep", "loc": "tests/test_race.py:8", "res": "", "detail": ""},
    ]
    if chose_t1:
        events.append({"step": 3, "t": 3000, "tid": "T1", "kind": "MEM_WRITE", "op": "write", "loc": "tests/test_race.py:21", "res": "shared_x", "detail": "ok"})
        events.append({"step": 4, "t": 4000, "tid": "T0", "kind": "MEM_READ", "op": "read", "loc": "tests/test_race.py:12", "res": "shared_x", "detail": "ok"})
        write_sched([0, 0, 1, 0])
    else:
        events.append({"step": 3, "t": 3000, "tid": "T0", "kind": "MEM_READ", "op": "read", "loc": "tests/test_race.py:12", "res": "shared_x", "detail": "wrong"})
        events.append({"step": 4, "t": 4000, "tid": "T1", "kind": "MEM_WRITE", "op": "write", "loc": "tests/test_race.py:21", "res": "shared_x", "detail": "wrong"})
        write_sched([0, 0, 0, 1])
    emit(events)
    if cfg.get("recordBranchPoints") or not passed:
        bp = {"step": 3, "chosenTid": 1 if chose_t1 else 0, "alternatives": [0 if chose_t1 else 1],
              "loc": "tests/test_race.py:8", "op": "prep"}
        with open(os.path.join(run_dir, "branch_points.json"), "w") as out:
            json.dump({"schemaVersion": "rewind-branch-points/v1", "runId": cfg.get("runId"),
                       "totalBranchPoints": 1, "truncated": False, "branchPoints": [bp]}, out)
    res = {
        "status": "pass" if passed else "fail",
        "exitCode": 0 if passed else 1,
        "steps": 4,
        "virtualTimeNs": 4000,
        "targetReached": True,
        "validCompletion": True,
        "replayable": True,
        "failure": None if passed else {"kind": "assertion", "message": "AssertionError: race lost", "step": 4,
                                        "location": {"file": "tests/test_race.py", "line": 12, "function": "test_race"}},
    }

with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump(res, out)
'
"#,
        )
        .unwrap();
        fs::set_permissions(&fake_py, fs::Permissions::from_mode(0o755)).unwrap();

        let cap_path = proj.join("cap.bin");
        fs::write(&cap_path, b"dummy").unwrap();
        let plan = make_python_repro_plan(
            &proj,
            &fake_py,
            "tests/test_race.py::test_race",
            Vec::new(),
            "AssertionError",
            "race lost",
        );

        let mut a = args(&proj, None);
        a.seeds = 4;
        a.store = Some(store_dir);
        a.json = true;

        let mut out = Vec::new();
        let _code = run_python_v2_repro_to(&a, &cap_path, &plan, None, &mut out).unwrap();
        let rep: Value = serde_json::from_slice(&out).unwrap();
        // Stage 2 must NOT short-circuit to deterministic_failure!
        let stage2 = rep["stages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == "baseline_isolated")
            .unwrap();
        assert_eq!(stage2["status"], "all_failed", "{rep}");
        assert!(rep["guidedOutcome"].is_object(), "{rep}");
        assert_eq!(rep["guidedOutcome"]["passed"], 3, "{rep}");
        assert_eq!(rep["guidedOutcome"]["failed"], 1, "{rep}");
        assert_eq!(rep["verdict"]["verdict"], "flake_proven", "{rep}");
        assert_eq!(rep["verdict"]["kind"], "schedule", "{rep}");
    }

    #[cfg(unix)]
    #[test]
    fn rt08_all_failing_baseline_with_zero_valid_instrumented_runs_is_inconclusive() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempdir().unwrap();
        let proj = tmp.path().join("proj");
        fs::create_dir_all(proj.join("tests")).unwrap();
        fs::write(proj.join("tests/test_race.py"), "").unwrap();
        let store_dir = tmp.path().join("store");

        let fake_py = tmp.path().join("fake_py.sh");
        fs::write(
            &fake_py,
            r#"#!/bin/sh
if [ "$2" = "pytest" ]; then
  junit=""
  for a in "$@"; do
    case "$a" in
      --junitxml=*) junit="${a#--junitxml=}" ;;
    esac
  done
  cat > "$junit" <<'XML'
<testsuite tests="1" failures="1">
  <testcase classname="tests.test_race" name="test_race" time="0.01">
    <failure type="AssertionError" message="race lost">tests/test_race.py:12: in test_race
E   AssertionError: race lost</failure>
  </testcase>
</testsuite>
XML
  exit 1
fi
# Worker fails harness/setup (targetReached=false) -> validRuns=0
exec /usr/bin/python3 -c '
import json, os
with open(os.environ["REWIND_CONFIG"]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump({"status":"harness_error","exitCode":2,"steps":0,"virtualTimeNs":0,"targetReached":False,"failure":None}, out)
'
"#,
        )
        .unwrap();
        fs::set_permissions(&fake_py, fs::Permissions::from_mode(0o755)).unwrap();

        let cap_path = proj.join("cap.bin");
        fs::write(&cap_path, b"dummy").unwrap();
        let plan = make_python_repro_plan(
            &proj,
            &fake_py,
            "tests/test_race.py::test_race",
            Vec::new(),
            "AssertionError",
            "race lost",
        );

        let mut a = args(&proj, None);
        a.seeds = 3;
        a.store = Some(store_dir);
        a.json = true;

        let mut out = Vec::new();
        let _code = run_python_v2_repro_to(&a, &cap_path, &plan, None, &mut out).unwrap();
        let rep: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(rep["verdict"]["verdict"], "inconclusive", "{rep}");
        let stage2 = rep["stages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == "baseline_isolated")
            .unwrap();
        assert_eq!(stage2["status"], "all_failed", "{rep}");
        assert!(
            rep["guidedOutcome"].is_object(),
            "Stage 4 must actually execute when baseline is all_failed: {rep}"
        );
        assert_eq!(rep["guidedOutcome"]["outcomeBreakdown"]["targetPass"], 0, "{rep}");
        assert_eq!(rep["guidedOutcome"]["outcomeBreakdown"]["targetFailure"], 0, "{rep}");
        assert_eq!(rep["guidedOutcome"]["outcomeBreakdown"]["harnessError"], 1, "{rep}");
    }

    #[test]
    fn rt08_stage5_verdict_guards_prevent_unsound_deterministic_failure() {
        use rewind_core::prove::{ProofVerification, PROOF_SCHEMA_VERSION};
        let mut proof = CausalProof {
            schema_version: PROOF_SCHEMA_VERSION.to_string(),
            verdict: ProofVerdict::ProvenDeterministic,
            cause_kind: "deterministic_bug".to_string(),
            common_prefix_steps: 2,
            minimal_diff_size: 0,
            pivot: None,
            flipped_order: None,
            minimal_events_diff: Vec::new(),
            pass_twin: None,
            fail_twin: None,
            necessity_proven: true,
            sufficiency_proven: true,
            verification: ProofVerification {
                pass_replayed_identical: false,
                fail_replayed_identical: true,
                prefix_identical: true,
            },
            explanation: "0 preemptions".to_string(),
            original_run_id: Some("r1".into()),
            target: Some("tests/a.py::test_x".into()),
            seed: Some(0),
            factor: None,
            build_evidence: None,
            probes_executed: 2,
            outcome_breakdown: Default::default(),
            snapshot_stats: None,
            replay_target: None,
            replay_config: None,
            signature_matched: Some(true),
        };
        let sig = ExpectedSignature {
            exception_type: Some("AssertionError".into()),
            ..Default::default()
        };

        // 1. Passing run seen in Stage 4 downgrades ProvenDeterministic -> FlakeSuspected.
        let (v, _, allow) = finalize_python_stage5_verdict(&proof, 0, true, 1, Some(&sig), "r1");
        assert!(matches!(v, ReproVerdict::FlakeSuspected { .. }), "{v:?}");
        assert!(!allow);

        // 2. Passing isolated run seen in Stage 2 (even when Stage 4 saw 0 passes) downgrades
        //    ProvenDeterministic -> FlakeSuspected and suppresses proven culprit ranges.
        let (v, detail, allow) = finalize_python_stage5_verdict(&proof, 1, false, 0, Some(&sig), "r1");
        assert!(matches!(v, ReproVerdict::FlakeSuspected { .. }), "{v:?}");
        assert!(detail.contains("isolated Stage 2"), "{detail}");
        assert!(!allow);

        // 3. Signature not confirmed when expected_sig is present -> FlakeSuspected.
        proof.signature_matched = None;
        let (v, _, allow) = finalize_python_stage5_verdict(&proof, 0, false, 0, Some(&sig), "r1");
        assert!(matches!(v, ReproVerdict::FlakeSuspected { .. }), "{v:?}");
        assert!(!allow);

        // 4. Replay verification false -> FlakeSuspected.
        proof.signature_matched = Some(true);
        proof.verification.fail_replayed_identical = false;
        let (v, _, allow) = finalize_python_stage5_verdict(&proof, 0, false, 0, Some(&sig), "r1");
        assert!(matches!(v, ReproVerdict::FlakeSuspected { .. }), "{v:?}");
        assert!(!allow);

        // 5. All safeguards satisfied (0 passes in both Stage 2 and Stage 4) -> DeterministicFailure allowed.
        proof.verification.fail_replayed_identical = true;
        let (v, _, allow) = finalize_python_stage5_verdict(&proof, 0, false, 0, Some(&sig), "r1");
        assert_eq!(v, ReproVerdict::DeterministicFailure);
        assert!(allow);
    }

    #[test]
    fn rt02_python_signature_stack_frame_matching() {
        let sig = ExpectedSignature {
            exception_type: Some("AssertionError".into()),
            stack_contains: vec!["test_race.py:12:test_race".into()],
            assertion_contains: vec!["race lost".into()],
            ..Default::default()
        };
        assert!(matches_expected_signature_text(
            &sig,
            "tests/test_race.py:12: in test_race\nE   AssertionError: race lost"
        ));
        assert!(matches_expected_signature_text(
            &sig,
            "File \"/app/tests/test_race.py\", line 12, in test_race\nAssertionError: race lost"
        ));
        // Wrong line number, wrong file, or wrong function must be rejected.
        assert!(!matches_expected_signature_text(
            &sig,
            "tests/test_race.py:120: in test_race\nE   AssertionError: race lost"
        ));
        assert!(!matches_expected_signature_text(
            &sig,
            "tests/other.py:12: in test_race\nE   AssertionError: race lost"
        ));
        assert!(!matches_expected_signature_text(
            &sig,
            "tests/test_race.py:12: in test_other\nE   AssertionError: race lost"
        ));
    }

    #[test]
    fn carbon_i17_bracketed_double_colon_in_testcase_name_is_not_treated_as_complete_nodeid() {
        let dir = tempdir().unwrap();
        let pkg = dir.path().join("tests");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(pkg.join("test_mod.py"), "def test_parse(): pass\n").unwrap();

        let node = resolve_pytest_junit_node_id(
            dir.path(),
            &[],
            "tests.test_mod",
            "test_parse[foo::bar]",
        );
        assert_eq!(node, "tests/test_mod.py::test_parse[foo::bar]");
        assert!(!is_valid_pytest_line_nodeid("test_parse[foo::bar]", &[]));
        assert!(is_valid_pytest_line_nodeid(
            "tests/test_mod.py::test_parse[foo::bar]",
            &[]
        ));
    }

    #[test]
    fn ag_rust_03_pytest_selector_containment_matches_file_and_class_targets() {
        // File-level selector matches functions, class methods, and parametrized cases inside the file.
        assert!(pytest_nodeid_matches_target("test_x.py::test_x", "test_x.py"));
        assert!(pytest_nodeid_matches_target(
            "tests/test_x.py::TestExample::test_m",
            "tests/test_x.py"
        ));
        assert!(pytest_nodeid_matches_target(
            "./tests\\test_x.py::test_m[a::b]",
            "tests/test_x.py"
        ));
        assert!(!pytest_nodeid_matches_target(
            "tests/test_other.py::test_x",
            "tests/test_x.py"
        ));

        // Class-level selector matches methods and nested classes inside the class, not siblings.
        assert!(pytest_nodeid_matches_target(
            "test_x.py::TestExample::test_x",
            "test_x.py::TestExample"
        ));
        assert!(pytest_nodeid_matches_target(
            "test_x.py::TestExample::Inner::test_x[1]",
            "test_x.py::TestExample"
        ));
        assert!(!pytest_nodeid_matches_target(
            "test_x.py::TestExample2::test_x",
            "test_x.py::TestExample"
        ));
        assert!(!pytest_nodeid_matches_target(
            "test_x.py::test_x",
            "test_x.py::TestExample"
        ));
        // Broader candidate never matches narrower target.
        assert!(!pytest_nodeid_matches_target(
            "test_x.py",
            "test_x.py::TestExample"
        ));

        // Parameterized selector preserves exact param matching.
        assert!(pytest_nodeid_matches_target(
            "test_x.py::test_x[1]",
            "test_x.py::test_x[1]"
        ));
        assert!(!pytest_nodeid_matches_target(
            "test_x.py::test_x[2]",
            "test_x.py::test_x[1]"
        ));
        assert!(!pytest_nodeid_matches_target(
            "test_x.py::test_x",
            "test_x.py::test_x[1]"
        ));
        assert!(pytest_nodeid_matches_target(
            "test_x.py::test_x[1]",
            "test_x.py::test_x"
        ));

        // JUnit XML resolution for file-level and class-level targets (both with and without __init__.py).
        let dir = tempdir().unwrap();
        assert_eq!(
            resolve_pytest_junit_node_id(dir.path(), &["tests/test_x.py"], "test_x", "test_fn"),
            "tests/test_x.py::test_fn"
        );
        assert_eq!(
            resolve_pytest_junit_node_id(
                dir.path(),
                &["tests/test_x.py::TestExample"],
                "tests.test_x.TestExample",
                "test_m"
            ),
            "tests/test_x.py::TestExample::test_m"
        );
        assert_eq!(
            resolve_pytest_junit_node_id(
                dir.path(),
                &["tests/test_x.py::TestExample"],
                "test_x.TestExample",
                "test_m[a]"
            ),
            "tests/test_x.py::TestExample::test_m[a]"
        );
    }

    #[cfg(unix)]
    #[test]
    fn ag_rust_03_and_08_python_repro_handles_file_class_targets_and_assertion_mentioning_missing_pytest() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempdir().unwrap();
        let proj = tmp.path().join("proj");
        fs::create_dir_all(proj.join("tests")).unwrap();
        fs::write(
            proj.join("tests/test_x.py"),
            "class TestExample:\n    def test_m(self):\n        assert False, 'No module named pytest'\n",
        )
        .unwrap();
        let store_dir = tmp.path().join("store");

        let fake_py = tmp.path().join("fake_py.sh");
        // Modes:
        // - class_fail_msg_no_pytest: pytest runs test_m inside TestExample; test assertion text
        //   contains "No module named pytest", JUnit records testcase failure, exit 1.
        // - missing_pytest: python -m pytest fails to launch (no junitxml, stderr has No module named pytest).
        fs::write(
            &fake_py,
            r#"#!/bin/sh
if [ "$2" = "pytest" ]; then
  if [ "$FAKE_PY_MODE" = "missing_pytest" ]; then
    echo "/usr/bin/python3: No module named pytest" >&2
    exit 1
  fi
  junit=""
  for a in "$@"; do
    case "$a" in
      --junitxml=*) junit="${a#--junitxml=}" ;;
    esac
  done
  cat > "$junit" <<'XML'
<testsuite tests="1" failures="1">
  <testcase classname="test_x.TestExample" name="test_m" time="0.01">
    <failure type="AssertionError" message="No module named pytest">tests/test_x.py:12: in TestExample.test_m
E   AssertionError: No module named pytest</failure>
  </testcase>
</testsuite>
XML
  echo "E   AssertionError: No module named pytest" >&2
  echo "FAILED tests/test_x.py::TestExample::test_m - AssertionError: No module named pytest"
  exit 1
fi

# rewindpy.worker -> valid deterministic fail
exec /usr/bin/python3 -c '
import json, os
with open(os.environ["REWIND_CONFIG"]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
mode = cfg["mode"]
events = [
    {"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""},
    {"step":1,"t":1000,"tid":"T0","kind":"STEP","op":"line","loc":"tests/test_x.py:12","res":"","detail":""},
]
with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
    for ev in events:
        out.write(json.dumps(ev, separators=(",", ":")) + "\n")
if mode != "replay":
    with open(os.path.join(run_dir, "schedule.bin"), "wb") as f:
        f.write(b"RWND\x01\x00\x00\x00" + (0).to_bytes(8, "little") + b"\x00\x00")
with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump({
        "status": "fail",
        "exitCode": 1,
        "steps": 1,
        "virtualTimeNs": 1000,
        "targetReached": True,
        "validCompletion": True,
        "replayable": True,
        "failure": {"kind": "assertion", "message": "AssertionError: No module named pytest", "step": 1,
                    "location": {"file": "tests/test_x.py", "line": 12, "function": "TestExample.test_m"}},
    }, out)
'
"#,
        )
        .unwrap();
        fs::set_permissions(&fake_py, fs::Permissions::from_mode(0o755)).unwrap();

        let cap_path = proj.join("cap.bin");
        fs::write(&cap_path, b"dummy").unwrap();

        let prev = env::var_os("FAKE_PY_MODE");
        env::set_var("FAKE_PY_MODE", "class_fail_msg_no_pytest");

        // 1. Class-level target `tests/test_x.py::TestExample` AND assertion containing
        //    "No module named pytest" must NOT report `victim_not_entered` or `rerun_launch_error`!
        let class_plan = make_python_repro_plan(
            &proj,
            &fake_py,
            "tests/test_x.py::TestExample",
            Vec::new(),
            "AssertionError",
            "No module named pytest",
        );
        let mut a = args(&proj, None);
        a.seeds = 1;
        a.store = Some(store_dir.clone());
        a.json = true;
        let mut out = Vec::new();
        let code = run_python_v2_repro_to(&a, &cap_path, &class_plan, None, &mut out).unwrap();
        let rep: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(code, 1, "{rep}");
        assert_ne!(rep["verdict"]["verdict"], "infrastructure", "{rep}");
        assert_eq!(rep["stages"][2]["name"], "baseline_isolated", "{rep}");
        assert_eq!(rep["stages"][2]["status"], "all_failed", "{rep}");

        // 2. File-level target `tests/test_x.py` also matches JUnit `tests/test_x.py::TestExample::test_m`.
        let file_plan = make_python_repro_plan(
            &proj,
            &fake_py,
            "tests/test_x.py",
            Vec::new(),
            "AssertionError",
            "No module named pytest",
        );
        let mut out_file = Vec::new();
        let code_file =
            run_python_v2_repro_to(&a, &cap_path, &file_plan, None, &mut out_file).unwrap();
        let rep_file: Value = serde_json::from_slice(&out_file).unwrap();
        assert_eq!(code_file, 1, "{rep_file}");
        assert_eq!(rep_file["stages"][2]["status"], "all_failed", "{rep_file}");

        // 3. True missing pytest (no JUnit, no executed-test evidence) STILL reports `rerun_launch_error`.
        env::set_var("FAKE_PY_MODE", "missing_pytest");
        let res_missing =
            run_python_pytest_uninstrumented(&class_plan, &[class_plan.target.as_str()]).unwrap();
        assert_eq!(res_missing.runner_started, Some(false));
        assert!(res_missing.launch_error.is_some());
        assert_eq!(
            classify_python_victim_outcome(&res_missing, &class_plan.target, None),
            VictimOutcome::LaunchError
        );

        match prev {
            Some(v) => env::set_var("FAKE_PY_MODE", v),
            None => env::remove_var("FAKE_PY_MODE"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn ah_rust_04_isolated_stage2_pass_downgrades_stage5_deterministic_and_suppresses_proven_culprits() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempdir().unwrap();
        let proj = tmp.path().join("proj");
        fs::create_dir_all(proj.join("tests")).unwrap();
        fs::write(proj.join("tests/test_flake.py"), "").unwrap();
        let store_dir = tmp.path().join("store");
        let call_count_file = tmp.path().join("iso_calls.txt");

        let fake_py = tmp.path().join("fake_py.sh");
        // Isolated pytest passes on run #1 and fails on run #2 (iso_pass=1, iso_matched_fail=1).
        // Instrumented worker fails on 1/1 seed with 0 preemptions (Stage 5 => ProvenDeterministic).
        fs::write(
            &fake_py,
            format!(
                r#"#!/bin/sh
if [ "$2" = "pytest" ]; then
  junit=""
  for a in "$@"; do
    case "$a" in
      --junitxml=*) junit="${{a#--junitxml=}}" ;;
    esac
  done
  n=0
  if [ -f "{cnt}" ]; then
    n=$(cat "{cnt}")
  fi
  n=$((n + 1))
  echo "$n" > "{cnt}"
  if [ "$n" = "1" ]; then
    cat > "$junit" <<'XML'
<testsuite tests="1" failures="0">
  <testcase classname="tests.test_flake" name="test_flake" time="0.01"/>
</testsuite>
XML
    exit 0
  fi
  cat > "$junit" <<'XML'
<testsuite tests="1" failures="1">
  <testcase classname="tests.test_flake" name="test_flake" time="0.01">
    <failure type="AssertionError" message="intermittent bug">tests/test_flake.py:12: in test_flake
E   AssertionError: intermittent bug</failure>
  </testcase>
</testsuite>
XML
  echo "FAILED tests/test_flake.py::test_flake - AssertionError: intermittent bug"
  exit 1
fi

exec /usr/bin/python3 -c '
import json, os
with open(os.environ["REWIND_CONFIG"]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
events = [
    {{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}},
    {{"step":1,"t":1000,"tid":"T0","kind":"STEP","op":"line","loc":"tests/test_flake.py:12","res":"","detail":""}},
]
with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
    for ev in events:
        out.write(json.dumps(ev, separators=(",", ":")) + "\n")
if cfg["mode"] != "replay":
    with open(os.path.join(run_dir, "schedule.bin"), "wb") as f:
        f.write(b"RWND\x01\x00\x00\x00" + (0).to_bytes(8, "little") + b"\x00\x00")
with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump({{
        "status": "fail",
        "exitCode": 1,
        "steps": 1,
        "virtualTimeNs": 1000,
        "targetReached": True,
        "validCompletion": True,
        "replayable": True,
        "failure": {{"kind": "assertion", "message": "AssertionError: intermittent bug", "step": 1,
                    "location": {{"file": "tests/test_flake.py", "line": 12, "function": "test_flake"}}}},
    }}, out)
'
"#,
                cnt = call_count_file.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&fake_py, fs::Permissions::from_mode(0o755)).unwrap();

        let cap_path = proj.join("cap.bin");
        fs::write(&cap_path, b"dummy").unwrap();
        let plan = make_python_repro_plan(
            &proj,
            &fake_py,
            "tests/test_flake.py::test_flake",
            Vec::new(),
            "AssertionError",
            "intermittent bug",
        );

        let mut a = args(&proj, None);
        a.seeds = 1;
        a.store = Some(store_dir);
        a.json = true;

        let mut out = Vec::new();
        let code = run_python_v2_repro_to(&a, &cap_path, &plan, None, &mut out).unwrap();
        let rep: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(code, 1, "{rep}");
        assert_eq!(rep["guidedOutcome"]["passed"], 0, "{rep}");
        assert_eq!(
            rep["verdict"]["verdict"], "flake_suspected",
            "isolated pass must downgrade ProvenDeterministic to flake_suspected: {rep}"
        );
        let culprit_ranges = rep["culpritRanges"].as_array().unwrap();
        assert!(
            culprit_ranges.iter().all(|c| c["proven"] == false),
            "downgraded verdict must suppress proven culprit ranges: {rep}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn ah_rust_05_order_probe_requires_actual_predecessor_execution_before_victim() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempdir().unwrap();
        let proj = tmp.path().join("proj");
        fs::create_dir_all(proj.join("tests")).unwrap();
        fs::write(proj.join("tests/test_order.py"), "").unwrap();
        let store_dir = tmp.path().join("store");

        let fake_py = tmp.path().join("fake_py.sh");
        // Isolated [victim] passes; multi-test [pred, victim] modes via FAKE_ORDER_MODE:
        // - skipped: pred is `<skipped/>`, victim fails
        // - deselected: only victim appears in JUnit, victim fails
        // - reordered_after: victim executes BEFORE pred, victim fails
        // - executed_before: pred passes BEFORE victim fails
        fs::write(
            &fake_py,
            r#"#!/bin/sh
if [ "$2" = "pytest" ]; then
  junit=""
  has_pred=0
  for a in "$@"; do
    case "$a" in
      --junitxml=*) junit="${a#--junitxml=}" ;;
      *test_pred*) has_pred=1 ;;
    esac
  done
  if [ "$has_pred" = "1" ]; then
    case "$FAKE_ORDER_MODE" in
      skipped)
        cat > "$junit" <<'XML'
<testsuite tests="2" failures="1" skipped="1">
  <testcase classname="tests.test_order" name="test_pred" time="0.00">
    <skipped/>
  </testcase>
  <testcase classname="tests.test_order" name="test_victim" time="0.01">
    <failure type="AssertionError" message="expected 2">tests/test_order.py:12: in test_victim
E   AssertionError: expected 2</failure>
  </testcase>
</testsuite>
XML
        exit 1
        ;;
      deselected)
        cat > "$junit" <<'XML'
<testsuite tests="1" failures="1">
  <testcase classname="tests.test_order" name="test_victim" time="0.01">
    <failure type="AssertionError" message="expected 2">tests/test_order.py:12: in test_victim
E   AssertionError: expected 2</failure>
  </testcase>
</testsuite>
XML
        exit 1
        ;;
      reordered_after)
        cat > "$junit" <<'XML'
<testsuite tests="2" failures="1">
  <testcase classname="tests.test_order" name="test_victim" time="0.01">
    <failure type="AssertionError" message="expected 2">tests/test_order.py:12: in test_victim
E   AssertionError: expected 2</failure>
  </testcase>
  <testcase classname="tests.test_order" name="test_pred" time="0.01"/>
</testsuite>
XML
        exit 1
        ;;
      executed_before)
        cat > "$junit" <<'XML'
<testsuite tests="2" failures="1">
  <testcase classname="tests.test_order" name="test_pred" time="0.01"/>
  <testcase classname="tests.test_order" name="test_victim" time="0.01">
    <failure type="AssertionError" message="expected 2">tests/test_order.py:12: in test_victim
E   AssertionError: expected 2</failure>
  </testcase>
</testsuite>
XML
        exit 1
        ;;
    esac
  else
    cat > "$junit" <<'XML'
<testsuite tests="1" failures="0">
  <testcase classname="tests.test_order" name="test_victim" time="0.01"/>
</testsuite>
XML
    exit 0
  fi
fi

exec /usr/bin/python3 -c '
import json, os
with open(os.environ["REWIND_CONFIG"]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
with open(os.path.join(run_dir, "events.jsonl"), "w") as f:
    f.write(json.dumps({"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}) + "\n")
with open(os.path.join(run_dir, ".worker_result.json"), "w") as f:
    json.dump({"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":1000,"targetReached":True,"validCompletion":True,"replayable":True,"failure":None}, f)
'
"#,
        )
        .unwrap();
        fs::set_permissions(&fake_py, fs::Permissions::from_mode(0o755)).unwrap();

        let cap_path = proj.join("cap.bin");
        fs::write(&cap_path, b"dummy").unwrap();
        let plan = make_python_repro_plan(
            &proj,
            &fake_py,
            "tests/test_order.py::test_victim",
            vec!["tests/test_order.py::test_pred"],
            "AssertionError",
            "expected 2",
        );

        let mut a = args(&proj, None);
        a.seeds = 1;
        a.store = Some(store_dir);
        a.json = true;

        let prev = env::var_os("FAKE_ORDER_MODE");
        for bad_mode in ["skipped", "deselected", "reordered_after"] {
            env::set_var("FAKE_ORDER_MODE", bad_mode);
            let mut out = Vec::new();
            let _code = run_python_v2_repro_to(&a, &cap_path, &plan, None, &mut out).unwrap();
            let rep: Value = serde_json::from_slice(&out).unwrap();
            assert_ne!(
                rep["verdict"]["verdict"], "flake_proven",
                "mode={bad_mode} must NOT certify FlakeProven(Order): {rep}"
            );
            assert_eq!(rep["orderProbe"]["orderDependent"], false, "{bad_mode}: {rep}");
            assert_eq!(rep["orderProbe"]["shuffledFailures"], 0, "{bad_mode}: {rep}");
            assert_eq!(
                rep["orderProbe"]["runs"][0]["victimOutcome"], "failed_matching",
                "{bad_mode}: victim matched signature, only lacked executed predecessor: {rep}"
            );
        }

        env::set_var("FAKE_ORDER_MODE", "executed_before");
        let mut out_ok = Vec::new();
        let code_ok = run_python_v2_repro_to(&a, &cap_path, &plan, None, &mut out_ok).unwrap();
        let rep_ok: Value = serde_json::from_slice(&out_ok).unwrap();
        assert_eq!(code_ok, 1, "{rep_ok}");
        assert_eq!(rep_ok["verdict"]["verdict"], "flake_proven", "{rep_ok}");
        assert_eq!(rep_ok["verdict"]["kind"], "order", "{rep_ok}");
        assert_eq!(rep_ok["orderProbe"]["orderDependent"], true, "{rep_ok}");
        assert_eq!(rep_ok["orderProbe"]["shuffledFailures"], 2, "{rep_ok}");
        assert_eq!(
            rep_ok["orderProbe"]["failingOrder"],
            serde_json::json!(["tests/test_order.py::test_pred", "tests/test_order.py::test_victim"]),
            "{rep_ok}"
        );

        match prev {
            Some(v) => env::set_var("FAKE_ORDER_MODE", v),
            None => env::remove_var("FAKE_ORDER_MODE"),
        }
    }
}
