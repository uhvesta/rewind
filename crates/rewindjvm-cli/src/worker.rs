use anyhow::Result;
use rewind_core::runner::{RunRequest, WorkerAdapter, WorkerCommand};
use rewind_core::schema::{DEFAULT_LOCALE, DEFAULT_TIMEZONE};
use std::env;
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

fn env_is_truthy(name: &str) -> bool {
    env::var(name)
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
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
        let has_gc_flag = self.jvm_args.iter().any(|arg| {
            ((arg.starts_with("-XX:+Use") || arg.starts_with("-XX:-Use")) && arg.ends_with("GC"))
                || arg == "-Xincgc"
                || arg == "-Xnoclassgc"
        });
        if !has_gc_flag {
            args.push("-XX:+UseSerialGC".to_string());
        }
        let has_perf_data_flag = self
            .jvm_args
            .iter()
            .any(|arg| arg == "-XX:+UsePerfData" || arg == "-XX:-UsePerfData");
        if !has_perf_data_flag {
            args.push("-XX:-UsePerfData".to_string());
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

    fn build_server_command(&self, req: &RunRequest) -> Result<Option<WorkerCommand>> {
        if req.perturbations.scrub_env
            || (!env_is_truthy("REWIND_WARM_WORKER") && !env_is_truthy("REWIND_JVM_WARM_WORKER"))
        {
            return Ok(None);
        }
        let mut cmd = self.build_command(req, Path::new(""), Path::new(""))?;
        cmd.args.push("--server".to_string());
        Ok(Some(cmd))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rewind_core::runner::RunMode;
    use rewind_core::schema::{PerturbationConfig, RuntimeKind, StrategyKind};
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct EnvVarGuard {
        saved: Vec<(&'static str, Option<String>)>,
    }

    impl EnvVarGuard {
        fn new(keys: &[&'static str]) -> Self {
            let saved = keys
                .iter()
                .map(|&k| (k, env::var(k).ok()))
                .collect();
            Self { saved }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            for (k, v) in &self.saved {
                match v {
                    Some(val) => env::set_var(k, val),
                    None => env::remove_var(k),
                }
            }
        }
    }

    fn sample_worker(jvm_args: Vec<&str>) -> JvmWorker {
        JvmWorker {
            java_exe: PathBuf::from("/usr/bin/java"),
            agent_jar: PathBuf::from("/opt/rewind-agent-all.jar"),
            classpath: "/tmp/classes:/opt/rewind-agent-all.jar".to_string(),
            jvm_args: jvm_args.into_iter().map(String::from).collect(),
            junit_mode: false,
            work_dir: PathBuf::from("/tmp/proj"),
        }
    }

    fn sample_req() -> RunRequest {
        RunRequest {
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
            first_concurrent_step: None,
            last_concurrent_step: None,
            pass_fast: false,
            no_cache: false,
        }
    }

    #[test]
    fn jvm_worker_builds_javaagent_and_rewind_runner_cmd() {
        let worker = sample_worker(vec!["-Xmx256m"]);
        let req = sample_req();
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
                "-XX:+UseSerialGC",
                "-XX:-UsePerfData",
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
        let worker = sample_worker(vec!["-XX:TieredStopAtLevel=4", "-Xmx256m"]);
        let mut req = sample_req();
        req.granularity = "sync".to_string();
        req.timezone = "America/New_York".to_string();
        req.locale = "en_US".to_string();
        let cmd = worker
            .build_command(&req, Path::new("/tmp/run"), Path::new("/tmp/run/.worker_config.json"))
            .unwrap();
        assert_eq!(
            cmd.args,
            vec![
                "-javaagent:/opt/rewind-agent-all.jar",
                "-Drewind.granularity=sync",
                "-XX:+UseSerialGC",
                "-XX:-UsePerfData",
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

    #[test]
    fn jvm_worker_respects_gc_and_perf_data_overrides() {
        let worker = sample_worker(vec!["-XX:+UseG1GC", "-XX:+UsePerfData"]);
        let req = sample_req();
        let cmd = worker
            .build_command(&req, Path::new("/tmp/run"), Path::new("/tmp/run/.worker_config.json"))
            .unwrap();
        assert!(!cmd.args.contains(&"-XX:+UseSerialGC".to_string()));
        assert!(!cmd.args.contains(&"-XX:-UsePerfData".to_string()));
        assert!(cmd.args.contains(&"-XX:+UseG1GC".to_string()));
        assert!(cmd.args.contains(&"-XX:+UsePerfData".to_string()));

        let incgc_worker = sample_worker(vec!["-Xincgc"]);
        let incgc_cmd = incgc_worker
            .build_command(&req, Path::new("/tmp/run"), Path::new("/tmp/run/.worker_config.json"))
            .unwrap();
        assert!(!incgc_cmd.args.contains(&"-XX:+UseSerialGC".to_string()));
        assert!(incgc_cmd.args.contains(&"-XX:-UsePerfData".to_string()));
    }

    #[test]
    fn jvm_worker_build_server_command_opt_in_and_scrub_env_exclusion() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvVarGuard::new(&["REWIND_WARM_WORKER", "REWIND_JVM_WARM_WORKER"]);

        env::remove_var("REWIND_WARM_WORKER");
        env::remove_var("REWIND_JVM_WARM_WORKER");

        let worker = sample_worker(vec!["-Xmx256m"]);
        let mut req = sample_req();
        assert!(worker.build_server_command(&req).unwrap().is_none());

        env::set_var("REWIND_WARM_WORKER", "YES");
        let cmd = worker
            .build_server_command(&req)
            .unwrap()
            .expect("REWIND_WARM_WORKER=YES should enable server command");
        assert_eq!(
            cmd.args.last().map(String::as_str),
            Some("--server")
        );
        assert_eq!(
            cmd.args.get(cmd.args.len() - 2).map(String::as_str),
            Some("dev.rewind.agent.RewindRunner")
        );

        env::remove_var("REWIND_WARM_WORKER");
        env::set_var("REWIND_JVM_WARM_WORKER", "true");
        let jvm_cmd = worker
            .build_server_command(&req)
            .unwrap()
            .expect("REWIND_JVM_WARM_WORKER=true should enable server command");
        assert_eq!(
            jvm_cmd.args.last().map(String::as_str),
            Some("--server")
        );

        req.perturbations.scrub_env = true;
        assert!(
            worker.build_server_command(&req).unwrap().is_none(),
            "scrub_env must disable warm worker server command"
        );
    }
}
