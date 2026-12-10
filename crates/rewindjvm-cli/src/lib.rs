pub mod agent;
pub mod worker;

use agent::{discover_jvm_env, find_agent_jar, find_java_executable, resolve_classpath};
use anyhow::{bail, Result};
use clap::Args;
use rewind_cli_common::cli::CheckArgs;
use rewind_cli_common::commands::{CliBackend, ResolvedRunContext};
use rewind_core::classpath_audit::{detect_classpath_duplicates, ClasspathDuplicate};
use rewind_core::hash::hash_jvm_inputs_with_config;
use rewind_core::runner::WorkerAdapter;
use rewind_core::schema::{
    RunRecord, RuntimeKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
};
use std::path::PathBuf;
use worker::JvmWorker;

#[derive(Clone, Debug, Default, Args)]
pub struct JvmCliExtra {
    #[arg(long, global = true, value_name = "CLASSPATH")]
    pub cp: Option<String>,

    #[arg(long, global = true, value_name = "PATH")]
    pub agent_jar: Option<PathBuf>,

    #[arg(long, global = true)]
    pub junit: bool,

    #[arg(long = "jvm-arg", global = true, value_name = "ARG")]
    pub jvm_args: Vec<String>,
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

impl CliBackend for JvmBackend {
    fn tool_name(&self) -> &'static str {
        "rewindjvm"
    }

    fn resolve_for_check(
        &self,
        args: &CheckArgs,
        timeout_virtual_ns: u64,
    ) -> Result<ResolvedRunContext> {
        if args.target.is_empty() {
            bail!("rewindjvm check requires a <TARGET> (e.g. dev.rewind.examples.CounterTest#testBuggy)");
        }
        let target = args.target.join(" ");
        let env_info = discover_jvm_env(self.extra.cp.as_deref(), self.extra.agent_jar.as_deref())?;

        let perturbations = args.resolved_perturbations();
        if perturbations.shuffle_classpath {
            warn_on_differing_classpath_duplicates(&env_info.classpath_entries);
        }
        let inputs_hash = hash_jvm_inputs_with_config(
            &env_info.agent_jar,
            &env_info.classpath_entries,
            &env_info.java_version,
            &target,
            args.max_steps,
            timeout_virtual_ns,
            &self.extra.jvm_args,
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &perturbations,
        )?;

        let target_kind = if self.extra.junit {
            "junit".to_string()
        } else {
            "method".to_string()
        };

        let adapter = JvmWorker {
            java_exe: env_info.java_exe,
            agent_jar: env_info.agent_jar,
            classpath: env_info.classpath_string,
            jvm_args: self.extra.jvm_args.clone(),
            junit_mode: self.extra.junit,
            work_dir: env_info.work_dir,
        };

        Ok(ResolvedRunContext {
            runtime: RuntimeKind::Jvm,
            runtime_version: env_info.java_version,
            target,
            target_kind,
            preempt_on: "line".to_string(),
            inputs_hash,
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
            perturbations,
            adapter: Box::new(adapter),
        })
    }

    fn resolve_for_existing(
        &self,
        record: &RunRecord,
    ) -> Result<(Box<dyn WorkerAdapter>, String, String)> {
        let work_dir = std::env::current_dir()?;

        // Recover java, agent_jar, classpath, jvm_args, junit_mode from recorded command unless overridden.
        let recorded = parse_recorded_command(&record.command);
        let rec_agent = recorded.agent;
        let rec_cp = recorded.classpath;
        let rec_junit = recorded.junit;
        let rec_jvm_args = recorded.jvm_args;

        let java_exe = record
            .command
            .first()
            .map(PathBuf::from)
            .filter(|p| p.is_file())
            .map(Ok)
            .unwrap_or_else(find_java_executable)?;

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

        let classpath = if let Some(ref cli_cp) = self.extra.cp {
            resolve_classpath(Some(cli_cp), &agent_jar, &work_dir).1
        } else if let Some(cp) = rec_cp {
            cp
        } else {
            resolve_classpath(None, &agent_jar, &work_dir).1
        };

        let junit_mode = self.extra.junit || rec_junit;
        let jvm_args = if self.extra.jvm_args.is_empty() {
            rec_jvm_args
        } else {
            self.extra.jvm_args.clone()
        };

        let target_kind = if junit_mode {
            "junit".to_string()
        } else {
            "method".to_string()
        };

        let adapter = JvmWorker {
            java_exe,
            agent_jar,
            classpath,
            jvm_args,
            junit_mode,
            work_dir,
        };

        Ok((Box::new(adapter), target_kind, "line".to_string()))
    }
}

struct RecordedJvmArgs {
    agent: Option<PathBuf>,
    classpath: Option<String>,
    junit: bool,
    jvm_args: Vec<String>,
}

fn parse_recorded_command(command: &[String]) -> RecordedJvmArgs {
    let mut rec_agent: Option<PathBuf> = None;
    let mut rec_cp: Option<String> = None;
    let mut rec_junit = false;
    let mut rec_jvm_args: Vec<String> = Vec::new();

    let mut iter = command.iter().skip(1).peekable();
    while let Some(arg) = iter.next() {
        if let Some(jar_str) = arg.strip_prefix("-javaagent:") {
            rec_agent = Some(PathBuf::from(jar_str));
        } else if arg == "-cp" || arg == "-classpath" {
            if let Some(cp_val) = iter.next() {
                rec_cp = Some(cp_val.clone());
            }
        } else if arg == "-Drewind.junit=true" {
            rec_junit = true;
        } else if arg.starts_with("-Drewind.granularity=")
            || arg.starts_with("-Duser.timezone=")
            || arg.starts_with("-Duser.language=")
            || arg.starts_with("-Duser.country=")
            || arg == "-XX:TieredStopAtLevel=1"
            || arg == "-XX:+UseSerialGC"
            || arg == "-XX:-UsePerfData"
        {
            // Forwarded from RunRequest or injected as defaults by JvmWorker::build_command.
        } else if arg == "dev.rewind.agent.RewindRunner" {
            break;
        } else {
            rec_jvm_args.push(arg.clone());
        }
    }

    RecordedJvmArgs {
        agent: rec_agent,
        classpath: rec_cp,
        junit: rec_junit,
        jvm_args: rec_jvm_args,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
