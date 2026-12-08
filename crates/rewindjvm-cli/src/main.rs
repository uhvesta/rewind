mod agent;
mod worker;

use agent::{discover_jvm_env, find_agent_jar, find_java_executable, resolve_classpath};
use anyhow::{bail, Result};
use clap::{Args, Parser};
use rewind_cli_common::cli::{CheckArgs, RewindCli};
use rewind_cli_common::commands::{run_cli, CliBackend, ResolvedRunContext};
use rewind_core::hash::hash_jvm_inputs_with_host;
use rewind_core::runner::WorkerAdapter;
use rewind_core::schema::{
    RunRecord, RuntimeKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
};
use std::path::PathBuf;
use worker::JvmWorker;

#[derive(Clone, Debug, Args)]
struct JvmCliExtra {
    #[arg(long, global = true, value_name = "CLASSPATH")]
    cp: Option<String>,

    #[arg(long, global = true, value_name = "PATH")]
    agent_jar: Option<PathBuf>,

    #[arg(long, global = true)]
    junit: bool,

    #[arg(long = "jvm-arg", global = true, value_name = "ARG")]
    jvm_args: Vec<String>,
}

struct JvmBackend {
    extra: JvmCliExtra,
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

        let inputs_hash = hash_jvm_inputs_with_host(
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
            adapter: Box::new(adapter),
        })
    }

    fn resolve_for_existing(
        &self,
        record: &RunRecord,
    ) -> Result<(Box<dyn WorkerAdapter>, String, String)> {
        let work_dir = std::env::current_dir()?;

        // Recover java, agent_jar, classpath, jvm_args, junit_mode from recorded command unless overridden.
        let mut rec_agent: Option<PathBuf> = None;
        let mut rec_cp: Option<String> = None;
        let mut rec_junit = false;
        let mut rec_jvm_args: Vec<String> = Vec::new();

        let mut iter = record.command.iter().skip(1).peekable();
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
            {
                // Forwarded from RunRequest on each execution.
            } else if arg == "dev.rewind.agent.RewindRunner" {
                break;
            } else {
                rec_jvm_args.push(arg.clone());
            }
        }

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

fn main() {
    let cli = RewindCli::<JvmCliExtra>::parse();
    let backend = JvmBackend {
        extra: cli.extra.clone(),
    };
    let code = run_cli(cli, &backend);
    std::process::exit(code);
}
