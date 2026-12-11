use anyhow::Result;
use rewind_core::prng::SplitMix64;
use rewind_core::runner::{RunRequest, WorkerAdapter, WorkerCommand};
use rewind_core::schema::{DEFAULT_LOCALE, DEFAULT_TIMEZONE};
use std::env;
use std::path::{Path, PathBuf};

/// Salt for deterministic classpath entry shuffling (`"REWINDCP"`).
pub const CLASSPATH_SHUFFLE_SALT: u64 = 0x5245_5749_4E44_4350;

fn is_agent_entry(entry: &Path, agent_jar: &Path) -> bool {
    if entry == agent_jar {
        return true;
    }
    if let (Ok(ca), Ok(cb)) = (std::fs::canonicalize(entry), std::fs::canonicalize(agent_jar)) {
        return ca == cb;
    }
    false
}

/// Deterministically shuffle non-agent classpath entries for `seed` while keeping `agent_jar` intact.
pub fn shuffle_classpath_for_seed(classpath: &str, agent_jar: &Path, seed: u64) -> String {
    let entries: Vec<PathBuf> = env::split_paths(classpath)
        .filter(|p| !p.as_os_str().is_empty())
        .collect();
    if entries.is_empty() {
        return String::new();
    }

    let mut is_agent = Vec::with_capacity(entries.len());
    let mut non_agent = Vec::new();
    for entry in &entries {
        if is_agent_entry(entry, agent_jar) {
            is_agent.push(true);
        } else {
            is_agent.push(false);
            non_agent.push(entry.clone());
        }
    }

    if non_agent.len() > 1 {
        let mut rng = SplitMix64::new(seed ^ CLASSPATH_SHUFFLE_SALT);
        for i in (1..non_agent.len()).rev() {
            let j = rng.next_bound((i + 1) as u64) as usize;
            non_agent.swap(i, j);
        }
    }

    let mut non_agent_iter = non_agent.into_iter();
    let mut reassembled = Vec::with_capacity(entries.len());
    for (idx, agent_flag) in is_agent.into_iter().enumerate() {
        if agent_flag {
            reassembled.push(entries[idx].clone());
        } else if let Some(next_entry) = non_agent_iter.next() {
            reassembled.push(next_entry);
        }
    }

    env::join_paths(reassembled)
        .map(|os| os.to_string_lossy().into_owned())
        .unwrap_or_else(|_| classpath.to_string())
}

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
        let effective_cp = if req.perturbations.shuffle_classpath {
            shuffle_classpath_for_seed(&self.classpath, &self.agent_jar, req.seed)
        } else {
            self.classpath.clone()
        };
        args.push("-cp".to_string());
        args.push(effective_cp);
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
            wall_timeout_ms: rewind_core::schema::DEFAULT_WALL_TIMEOUT_MS,
            forced_step: None,
            forced_tid: None,
            record_branch_points: false,
            port_isolation: false,
            port_range_base: None,
            port_range_size: None,
            netns: false,
            snapshot: rewind_core::snapshot::SnapshotRunConfig::default(),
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

    #[test]
    fn shuffle_classpath_for_seed_is_deterministic_and_keeps_agent_jar_intact() {
        let agent = Path::new("/opt/rewind-agent-all.jar");
        let cp = env::join_paths([
            Path::new("/tmp/a.jar"),
            Path::new("/tmp/b.jar"),
            Path::new("/tmp/c.jar"),
            Path::new("/tmp/d.jar"),
            agent,
        ])
        .unwrap()
        .to_string_lossy()
        .into_owned();

        let s1_a = shuffle_classpath_for_seed(&cp, agent, 1);
        let s1_b = shuffle_classpath_for_seed(&cp, agent, 1);
        assert_eq!(s1_a, s1_b);

        let parts_1: Vec<PathBuf> = env::split_paths(&s1_a).collect();
        assert_eq!(parts_1.len(), 5);
        assert_eq!(parts_1[4], agent);

        let mut found_different = false;
        for seed in 2..20u64 {
            let shuffled = shuffle_classpath_for_seed(&cp, agent, seed);
            let parts: Vec<PathBuf> = env::split_paths(&shuffled).collect();
            assert_eq!(parts[4], agent);
            if shuffled != s1_a {
                found_different = true;
                break;
            }
        }
        assert!(found_different, "expected distinct seeds to permute non-agent entries");

        assert_eq!(shuffle_classpath_for_seed("", agent, 7), "");
        assert_eq!(
            shuffle_classpath_for_seed("/opt/rewind-agent-all.jar", agent, 7),
            "/opt/rewind-agent-all.jar"
        );
    }

    #[test]
    fn jvm_worker_shuffles_classpath_only_when_perturbation_enabled() {
        let agent = PathBuf::from("/opt/rewind-agent-all.jar");
        let cp = env::join_paths([
            Path::new("/tmp/one.jar"),
            Path::new("/tmp/two.jar"),
            Path::new("/tmp/three.jar"),
            Path::new("/tmp/four.jar"),
            agent.as_path(),
        ])
        .unwrap()
        .to_string_lossy()
        .into_owned();

        let worker = JvmWorker {
            java_exe: PathBuf::from("/usr/bin/java"),
            agent_jar: agent.clone(),
            classpath: cp.clone(),
            jvm_args: Vec::new(),
            junit_mode: false,
            work_dir: PathBuf::from("/tmp/proj"),
        };

        let mut req = sample_req();
        req.seed = 42;
        let cmd_plain = worker
            .build_command(&req, Path::new("/tmp/run"), Path::new("/tmp/run/.worker_config.json"))
            .unwrap();
        let cp_idx = cmd_plain.args.iter().position(|a| a == "-cp").unwrap() + 1;
        assert_eq!(cmd_plain.args[cp_idx], cp);

        req.perturbations.shuffle_classpath = true;
        let cmd_shuffled = worker
            .build_command(&req, Path::new("/tmp/run"), Path::new("/tmp/run/.worker_config.json"))
            .unwrap();
        let cp_idx_s = cmd_shuffled.args.iter().position(|a| a == "-cp").unwrap() + 1;
        assert_eq!(
            cmd_shuffled.args[cp_idx_s],
            shuffle_classpath_for_seed(&cp, &agent, 42)
        );
        let parts: Vec<PathBuf> = env::split_paths(&cmd_shuffled.args[cp_idx_s]).collect();
        assert_eq!(parts.last(), Some(&agent));
    }
}
