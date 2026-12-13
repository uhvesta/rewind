//! `rewind repro` input preparation for every capsule format (F-TRUST-04).
//!
//! `rewind-capsule/v1` capsules go straight to the 6-stage pipeline; `rewind-bazel-capsule/v1`
//! capsules are replayed through the local Bazel (`super::bazel`, F-TRUST-05). A binary
//! `capsule-v2.bin` from `rewind import-failure` is only a failure anchor (target id,
//! exception, message, frames): it records no launch inputs. For a JVM test target whose
//! launch resolves locally (`--cp`, or the same Gradle/Maven/heuristic resolution
//! `rewind check` uses under `--dir`, plus the local JDK) it is converted into a local
//! `CapsuleV1` that then flows through the common pipeline. Nothing recorded in the capsule is
//! executed: only its target string (validated) and its failure text are used. Anything else
//! yields a diagnosis-only `rewind-repro/v1` report naming what is missing.

use super::ReproArgs;
use crate::pointers::shell_quote_arg;
use anyhow::{bail, Result};
use rewind_core::capsule::{
    hash_classpath_entry, load_capsule_file, CapsuleClasspathEntry, CapsuleExceptionEntry,
    CapsuleFailure, CapsuleHostInfo, CapsuleTestLaunch, CapsuleTestRun, CapsuleV1,
    LoadedCapsule, CAPSULE_SCHEMA_VERSION,
};
use rewind_core::capsule_v2::CapsuleV2;
use rewind_core::repro::{
    extract_expected_signature_from_capsule, ReproReport, ReproStageRecord, ReproVerdict,
    REPRO_SCHEMA_VERSION,
};
use std::path::{Path, PathBuf};

/// Anchor target id `import-failure` writes when the log names no test.
const SYNTHETIC_TARGET: &str = "unknown_target";
/// `profileTier` of a `CapsuleV1` synthesized from an imported anchor.
pub const IMPORTED_PROFILE_TIER: &str = "imported";
const IMPORTED_TASK_PATH: &str = ":imported";

/// What `handle_repro` should do with the capsule at `CAPSULE_PATH`.
#[derive(Debug)]
pub enum PreparedCapsule {
    /// Run the common 6-stage pipeline on this capsule.
    Run(Box<CapsuleV1>),
    /// Imported anchor whose launch cannot be built locally: emit this report and stop.
    DiagnosisOnly(Box<ReproReport>),
    /// `rewind-bazel-capsule/v1`: replay through the local Bazel (`super::bazel`).
    BazelReplay(Box<rewind_core::bazel_wrap::BazelCapsuleV1>),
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
    if target.len() > 1024 {
        bail!("test target is longer than 1024 bytes");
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
                system_properties: Default::default(),
                env_vars: Default::default(),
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
            os: recorded_prop(cap, &["os.name"]).unwrap_or_default(),
            os_version: recorded_prop(cap, &["os.version"]),
            arch: recorded_prop(cap, &["os.arch"]),
            available_processors: recorded_prop(
                cap,
                &["rewind.availableProcessors", "availableProcessors", "NUMBER_OF_PROCESSORS"],
            )
            .and_then(|v| v.parse().ok()),
            jvm_version: recorded_prop(cap, &["java.version", "java.runtime.version"]),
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

    let mut stages = vec![ReproStageRecord {
        stage: 0,
        name: "capsule_decode".to_string(),
        status: "ok".to_string(),
        detail: format!(
            "rewind-capsule-v2 (RWCAP002) imported failure anchor: target={}, exception={}, stackFrames={}, workerPrefixTests={} (not replayed); the capsule records no launch inputs",
            if anchor_usable { anchor_target } else { "not recorded" },
            if anchor.exception_class.is_empty() { "not recorded" } else { anchor.exception_class.as_str() },
            anchor.stack_frames.len(),
            cap.env_file_table.worker_prefix_tests.len()
        ),
    }];

    let missing = match target.as_deref() {
        None => Missing::Target,
        Some(t) => match classify_target(t) {
            TargetKind::Python => Missing::PythonRuntime,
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
                        let capsule = synthesize_capsule_v1(cap, t, Some(&launch), now_utc());
                        eprintln!(
                            "repro: imported capsule-v2 anchor -> local launch for {t} (java={}, {} classpath entries, workDir={}); only the target id and failure text come from the capsule",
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
        let stem = capsule_path.file_stem()?.to_string_lossy().into_owned();
        let path = capsule_path.with_file_name(format!("{stem}.expected-signature.json"));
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
    PythonRuntime,
    NotJvmTest,
    Launch(String),
}

impl Missing {
    fn reason(&self, target: Option<&str>) -> String {
        let t = target.unwrap_or("");
        match self {
            Missing::Target => "diagnosis_only: missing target: the imported log names no test (anchor target not recorded); pass --target <pkg.Class#method> to reproduce a JVM test".to_string(),
            Missing::PythonRuntime => format!(
                "diagnosis_only: unsupported runtime for capsule repro: '{t}' is a pytest node id and capsule repro drives JVM (JUnit) launches only; run `rewind check` on it from the Python project root"
            ),
            Missing::NotJvmTest => format!(
                "diagnosis_only: missing target: '{t}' is not a JVM test id (pkg.Class or pkg.Class#method); pass --target <pkg.Class#method>"
            ),
            Missing::Launch(why) => format!(
                "diagnosis_only: missing classpath: no local JVM launch could be resolved for '{t}': {why}"
            ),
        }
    }
}

fn diagnosis_next(
    capsule_path: &Path,
    dir: &Path,
    target: Option<&str>,
    missing: &Missing,
    sig_path: Option<&Path>,
) -> Vec<String> {
    let cap = shell_quote_arg(&capsule_path.to_string_lossy());
    let dir_flag = if dir == Path::new(".") {
        String::new()
    } else {
        format!(" --dir {}", shell_quote_arg(&dir.to_string_lossy()))
    };
    let sig_flag = sig_path
        .map(|p| format!(" --signature-file {}", shell_quote_arg(&p.to_string_lossy())))
        .unwrap_or_default();
    let placeholder = shell_quote_arg("<pkg.Class#method>");
    let mut next = Vec::new();
    match (missing, target) {
        (Missing::Target | Missing::NotJvmTest, _) | (_, None) => {
            next.push(format!("rewind repro {cap}{dir_flag} --target {placeholder}"));
        }
        (Missing::PythonRuntime, Some(t)) => {
            let t = shell_quote_arg(t);
            next.push(format!("rewind check --seeds 200{sig_flag} -- {t}"));
            next.push(format!("rewind why-no-repro --target {t} --capsule {cap}"));
        }
        (Missing::Launch(_), Some(t)) => {
            let t = shell_quote_arg(t);
            next.push(format!(
                "rewind repro {cap}{dir_flag} --target {t} --cp {}",
                shell_quote_arg("<CLASSPATH>")
            ));
            next.push(format!("rewind check --seeds 200{sig_flag} -- {t}"));
        }
    }
    next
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
        assert_eq!(words.first().map(String::as_str), Some("rewind"), "{cmd}");
        if let Err(e) = crate::RewindUnifiedCli::try_parse_from(&words) {
            panic!("next command does not parse: {cmd}\n{e}");
        }
        assert!(!cmd.contains(SYNTHETIC_TARGET), "next must not name {SYNTHETIC_TARGET}: {cmd}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rewind_core::capsule_v2::FailureAnchor;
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
        assert!(reason(&report).starts_with("diagnosis_only: unsupported runtime"));
        let sig_path = tmp.path().join("v2.expected-signature.json");
        assert!(sig_path.is_file());
        assert!(report.next_commands[0].starts_with("rewind check --seeds 200 --signature-file "));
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
}
