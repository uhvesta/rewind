use anyhow::Result;
use rewind_core::runner::{RunRequest, WorkerAdapter, WorkerCommand};
use rewind_core::schema::{DEFAULT_LOCALE, DEFAULT_TIMEZONE};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct JvmWorker {
    pub java_exe: PathBuf,
    pub agent_jar: PathBuf,
    pub classpath: String,
    pub jvm_args: Vec<String>,
    pub junit_mode: bool,
    pub work_dir: PathBuf,
}

impl WorkerAdapter for JvmWorker {
    fn build_command(
        &self,
        req: &RunRequest,
        _run_dir: &Path,
        _config_path: &Path,
    ) -> Result<WorkerCommand> {
        let mut args = Vec::new();
        args.push(format!("-javaagent:{}", self.agent_jar.display()));
        if self.junit_mode {
            args.push("-Drewind.junit=true".to_string());
        }
        let has_granularity_flag = self
            .jvm_args
            .iter()
            .any(|arg| arg.starts_with("-Drewind.granularity="));
        if !has_granularity_flag {
            let gran = if req.granularity.is_empty() {
                "full"
            } else {
                req.granularity.as_str()
            };
            args.push(format!("-Drewind.granularity={gran}"));
        }
        let has_tiered_flag = self.jvm_args.iter().any(|arg| {
            arg.starts_with("-XX:Tiered")
                || arg.starts_with("-XX:+Tiered")
                || arg.starts_with("-XX:-Tiered")
        });
        if !has_tiered_flag {
            args.push("-XX:TieredStopAtLevel=1".to_string());
        }
        let tz = if req.timezone.is_empty() {
            DEFAULT_TIMEZONE
        } else {
            req.timezone.as_str()
        };
        let locale = if req.locale.is_empty() {
            DEFAULT_LOCALE
        } else {
            req.locale.as_str()
        };
        let (lang, country) = if locale.eq_ignore_ascii_case("ROOT") || locale == "C" {
            ("", "")
        } else if let Some((l, c)) = locale.split_once('_').or_else(|| locale.split_once('-')) {
            (l, c)
        } else {
            (locale, "")
        };
        if !self.jvm_args.iter().any(|a| a.starts_with("-Duser.timezone=")) {
            args.push(format!("-Duser.timezone={tz}"));
        }
        if !self.jvm_args.iter().any(|a| a.starts_with("-Duser.language=")) {
            args.push(format!("-Duser.language={lang}"));
        }
        if !self.jvm_args.iter().any(|a| a.starts_with("-Duser.country=")) {
            args.push(format!("-Duser.country={country}"));
        }
        for jvm_arg in &self.jvm_args {
            args.push(jvm_arg.clone());
        }
        args.push("-cp".to_string());
        args.push(self.classpath.clone());
        args.push("dev.rewind.agent.RewindRunner".to_string());

        Ok(WorkerCommand {
            program: self.java_exe.to_string_lossy().into_owned(),
            args,
            env: vec![("TZ".to_string(), tz.to_string())],
            cwd: Some(self.work_dir.clone()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rewind_core::runner::RunMode;
    use rewind_core::schema::{PerturbationConfig, RuntimeKind, StrategyKind};

    #[test]
    fn jvm_worker_builds_javaagent_and_rewind_runner_cmd() {
        let worker = JvmWorker {
            java_exe: PathBuf::from("/usr/bin/java"),
            agent_jar: PathBuf::from("/opt/rewind-agent-all.jar"),
            classpath: "/tmp/classes:/opt/rewind-agent-all.jar".to_string(),
            jvm_args: vec!["-Xmx256m".to_string()],
            junit_mode: false,
            work_dir: PathBuf::from("/tmp/proj"),
        };
        let req = RunRequest {
            runtime: RuntimeKind::Jvm,
            target: "dev.rewind.examples.CounterTest#test".to_string(),
            mode: RunMode::Check,
            strategy: StrategyKind::Pct,
            seed: 7,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 30_000_000_000,
            debug: false,
            inputs_hash: "sha256:00".to_string(),
            runtime_version: "17.0.5".to_string(),
            unmanaged_block_ms: 2000,
            target_kind: "method".to_string(),
            preempt_on: "line".to_string(),
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".to_string(),
            virtual_cpus: 4,
            timezone: "UTC".to_string(),
            locale: "ROOT".to_string(),
            perturbations: PerturbationConfig::default(),
            pct_horizon: None,
            conflict_sites: Vec::new(),
        };
        let cmd = worker
            .build_command(&req, Path::new("/tmp/run"), Path::new("/tmp/run/.worker_config.json"))
            .unwrap();
        assert_eq!(cmd.program, "/usr/bin/java");
        assert_eq!(
            cmd.args,
            vec![
                "-javaagent:/opt/rewind-agent-all.jar",
                "-Drewind.granularity=full",
                "-XX:TieredStopAtLevel=1",
                "-Duser.timezone=UTC",
                "-Duser.language=",
                "-Duser.country=",
                "-Xmx256m",
                "-cp",
                "/tmp/classes:/opt/rewind-agent-all.jar",
                "dev.rewind.agent.RewindRunner",
            ]
        );
        assert_eq!(cmd.env, vec![("TZ".to_string(), "UTC".to_string())]);
    }

    #[test]
    fn jvm_worker_forwards_sync_granularity_and_respects_user_tiered_flag() {
        let worker = JvmWorker {
            java_exe: PathBuf::from("/usr/bin/java"),
            agent_jar: PathBuf::from("/opt/rewind-agent-all.jar"),
            classpath: "/tmp/classes:/opt/rewind-agent-all.jar".to_string(),
            jvm_args: vec!["-XX:TieredStopAtLevel=4".to_string(), "-Xmx256m".to_string()],
            junit_mode: false,
            work_dir: PathBuf::from("/tmp/proj"),
        };
        let req = RunRequest {
            runtime: RuntimeKind::Jvm,
            target: "dev.rewind.examples.CounterTest#test".to_string(),
            mode: RunMode::Check,
            strategy: StrategyKind::Pct,
            seed: 7,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 30_000_000_000,
            debug: false,
            inputs_hash: "sha256:00".to_string(),
            runtime_version: "17.0.5".to_string(),
            unmanaged_block_ms: 2000,
            target_kind: "method".to_string(),
            preempt_on: "line".to_string(),
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "sync".to_string(),
            virtual_cpus: 4,
            timezone: "America/New_York".to_string(),
            locale: "en_US".to_string(),
            perturbations: PerturbationConfig::default(),
            pct_horizon: None,
            conflict_sites: Vec::new(),
        };
        let cmd = worker
            .build_command(&req, Path::new("/tmp/run"), Path::new("/tmp/run/.worker_config.json"))
            .unwrap();
        assert_eq!(
            cmd.args,
            vec![
                "-javaagent:/opt/rewind-agent-all.jar",
                "-Drewind.granularity=sync",
                "-Duser.timezone=America/New_York",
                "-Duser.language=en",
                "-Duser.country=US",
                "-XX:TieredStopAtLevel=4",
                "-Xmx256m",
                "-cp",
                "/tmp/classes:/opt/rewind-agent-all.jar",
                "dev.rewind.agent.RewindRunner",
            ]
        );
        assert_eq!(
            cmd.env,
            vec![("TZ".to_string(), "America/New_York".to_string())]
        );
    }
}
