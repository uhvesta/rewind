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
    pub environment: Vec<(String, String)>,
    pub junit_mode: bool,
    pub work_dir: PathBuf,
}

/// Keep the classpath one quoted token even for spaces, quotes and Windows paths.
pub fn classpath_args(cp: &str, run_dir: &Path) -> Result<Vec<String>> {
    if cp.len() <= 8192 && env::split_paths(cp).take(33).count() <= 32 {
        return Ok(vec!["-cp".into(), cp.into()]);
    }
    let dir = if run_dir.as_os_str().is_empty() {
        env::temp_dir()
    } else {
        run_dir.to_owned()
    };
    std::fs::create_dir_all(&dir)?;
    let name = format!(
        "rewind-{}-{}.args",
        std::process::id(),
        rewind_core::hash::sha256_hex(cp.as_bytes())
    );
    let file = dir.canonicalize()?.join(name);
    let escaped = cp
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r");
    let content = format!("-cp \"{escaped}\"\n");
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _lock = LOCK.lock().unwrap();
    if std::fs::read_to_string(&file).ok().as_ref() != Some(&content) {
        use std::io::Write;
        std::fs::File::create_new(&file)?.write_all(content.as_bytes())?;
    }
    Ok(vec![format!("@{}", file.display())])
}

pub(crate) fn recorded_classpath(arg: &str) -> Option<String> {
    let path = Path::new(arg.strip_prefix('@')?);
    if !path.file_name()?.to_str()?.starts_with("rewind-") {
        return None;
    }
    let content = std::fs::read_to_string(path).ok()?;
    let mut chars = content
        .strip_prefix("-cp \"")?
        .strip_suffix("\"\n")?
        .chars();
    let mut cp = String::new();
    while let Some(c) = chars.next() {
        cp.push(if c == '\\' {
            match chars.next()? {
                'n' => '\n',
                'r' => '\r',
                other => other,
            }
        } else {
            c
        });
    }
    Some(cp)
}

/// Parse a JVM version string (such as `"1.8.0_412"`, `"17.0.5"`, `"21"`, `"21-ea"`, or `"25.0.1"`)
/// into its major feature release number.
pub fn parse_java_major_version(version_str: &str) -> Option<u16> {
    let s = version_str.trim().trim_matches('"').trim_matches('\'');
    if s.is_empty() {
        return None;
    }
    let first_digits: String = s.chars().take_while(|c| c.is_ascii_digit()).collect();
    if first_digits.is_empty() {
        return None;
    }
    let first: u16 = first_digits.parse().ok()?;
    if first == 1 {
        let rest = s.get(first_digits.len()..)?;
        if let Some(after_dot) = rest.strip_prefix('.') {
            let second_digits: String = after_dot
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if !second_digits.is_empty() {
                return second_digits.parse().ok();
            }
        }
    }
    Some(first)
}

fn read_jdk_release_major_version(java_exe: &Path) -> Option<u16> {
    let release_path = java_exe.parent()?.parent()?.join("release");
    let contents = std::fs::read_to_string(release_path).ok()?;
    for line in contents.lines() {
        if let Some(val) = line.trim().strip_prefix("JAVA_VERSION=") {
            if let Some(ver) = parse_java_major_version(val) {
                return Some(ver);
            }
        }
    }
    None
}

fn resolve_jdk_major_version(java_exe: &Path, req: &RunRequest) -> Option<u16> {
    if let Some(v) = req.snapshot.jdk_version {
        return Some(v);
    }
    if !req.runtime_version.trim().is_empty() {
        if let Some(v) = parse_java_major_version(&req.runtime_version) {
            return Some(v);
        }
    }
    read_jdk_release_major_version(java_exe)
}

pub(crate) fn is_byte_buddy_agent_jar_name(name: &str) -> bool {
    let jar_name = name.split('=').next().unwrap_or(name);
    jar_name.starts_with("byte-buddy-agent")
        && jar_name.to_ascii_lowercase().ends_with(".jar")
}

fn has_byte_buddy_agent_arg(jvm_args: &[String]) -> bool {
    jvm_args.iter().any(|arg| {
        arg.strip_prefix("-javaagent:").is_some_and(|path_str| {
            Path::new(path_str)
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(is_byte_buddy_agent_jar_name)
        })
    })
}

fn find_byte_buddy_agent_jar(classpath: &str) -> Option<PathBuf> {
    env::split_paths(classpath).find(|entry| {
        entry
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(is_byte_buddy_agent_jar_name)
    })
}

impl WorkerAdapter for JvmWorker {
    fn build_command(
        &self,
        req: &RunRequest,
        run_dir: &Path,
        _config_path: &Path,
    ) -> Result<WorkerCommand> {
        let effective_cp = if req.perturbations.shuffle_classpath {
            shuffle_classpath_for_seed(&self.classpath, &self.agent_jar, req.seed)
        } else {
            self.classpath.clone()
        };

        let mut args = Vec::new();
        args.push(format!("-javaagent:{}", self.agent_jar.display()));
        if resolve_jdk_major_version(&self.java_exe, req).is_some_and(|v| v >= 21)
            && !has_byte_buddy_agent_arg(&self.jvm_args)
        {
            if let Some(bb_jar) = find_byte_buddy_agent_jar(&effective_cp) {
                args.push(format!("-javaagent:{}", bb_jar.display()));
            }
        }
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
        let tz = if req.perturbations.clock_epoch == Some(rewind_core::schema::ClockEpoch::Dst)
            && (req.timezone.is_empty() || req.timezone == DEFAULT_TIMEZONE)
        {
            "America/Los_Angeles"
        } else if req.timezone.is_empty() {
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
        args.extend(classpath_args(&effective_cp, run_dir)?);
        args.push("dev.rewind.agent.RewindRunner".to_string());

        Ok(WorkerCommand {
            program: self.java_exe.to_string_lossy().into_owned(),
            args,
            env: std::iter::once(("TZ".to_string(), tz.to_string()))
                .chain(self.environment.iter().cloned())
                .collect(),
            cwd: Some(self.work_dir.clone()),
        })
    }

    fn build_server_command(&self, req: &RunRequest) -> Result<Option<WorkerCommand>> {
        if req.perturbations.scrub_env
            || req.no_warm_pool
            || env::var("REWIND_NO_WARM_POOL")
                .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true"))
            || env::var("REWIND_WARM_POOL")
                .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false"))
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
            environment: Vec::new(),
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
            no_warm_pool: false,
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
    fn long_classpath_argfile_round_trip() {
        let dir = crate::agent::tests::TestTempDir::new("args");
        for cp in [
            "x".repeat(8193),
            vec![r#"a b\c"d"#; 33].join(if cfg!(windows) { ";" } else { ":" }),
        ] {
            let args = classpath_args(&cp, dir.path()).unwrap();
            assert_eq!(args.len(), 1);
            assert_eq!(recorded_classpath(&args[0]), Some(cp));
        }
    }

    #[test]
    fn server_defaults_on_and_respects_opt_out() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvVarGuard::new(&["REWIND_NO_WARM_POOL", "REWIND_WARM_POOL"]);
        env::remove_var("REWIND_NO_WARM_POOL");
        env::remove_var("REWIND_WARM_POOL");
        let worker = sample_worker(vec![]);
        let mut req = sample_req();
        let cmd = worker.build_server_command(&req).unwrap().unwrap();
        assert_eq!(cmd.args.last().unwrap(), "--server");
        for (key, value) in [("REWIND_NO_WARM_POOL", "true"), ("REWIND_WARM_POOL", "0")] {
            env::set_var(key, value);
            assert!(worker.build_server_command(&req).unwrap().is_none());
            env::remove_var(key);
        }
        req.no_warm_pool = true;
        assert!(worker.build_server_command(&req).unwrap().is_none());
        req.no_warm_pool = false;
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
            environment: Vec::new(),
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

    #[test]
    fn parse_java_major_version_handles_legacy_lts_and_ea_formats() {
        assert_eq!(parse_java_major_version("1.8.0_412"), Some(8));
        assert_eq!(parse_java_major_version("17.0.5"), Some(17));
        assert_eq!(parse_java_major_version("21"), Some(21));
        assert_eq!(parse_java_major_version("21.0.5"), Some(21));
        assert_eq!(parse_java_major_version("21-ea"), Some(21));
        assert_eq!(parse_java_major_version("25.0.1"), Some(25));
        assert_eq!(parse_java_major_version("\"21.0.5\""), Some(21));
        assert_eq!(parse_java_major_version(""), None);
    }

    #[test]
    fn jvm_worker_auto_forwards_byte_buddy_agent_on_jdk_21_plus_only_without_duplicates() {
        let bb_jar = PathBuf::from("/m2/byte-buddy-agent-1.14.17.jar");
        let cp = env::join_paths([
            Path::new("/tmp/classes"),
            bb_jar.as_path(),
            Path::new("/opt/rewind-agent-all.jar"),
        ])
        .unwrap()
        .to_string_lossy()
        .into_owned();

        // 1. JDK 21+ forwards byte-buddy-agent right after rewind-agent-all.jar.
        let mut worker = sample_worker(vec!["-Xmx256m"]);
        worker.classpath = cp.clone();
        let mut req21 = sample_req();
        req21.runtime_version = "21.0.5".to_string();
        let cmd21 = worker
            .build_command(&req21, Path::new("/tmp/run"), Path::new("/tmp/run/.worker_config.json"))
            .unwrap();
        assert_eq!(cmd21.args[0], "-javaagent:/opt/rewind-agent-all.jar");
        assert_eq!(
            cmd21.args[1],
            format!("-javaagent:{}", bb_jar.display())
        );

        // 2. JDK 17 does NOT forward byte-buddy-agent.
        let mut req17 = sample_req();
        req17.runtime_version = "17.0.5".to_string();
        let cmd17 = worker
            .build_command(&req17, Path::new("/tmp/run"), Path::new("/tmp/run/.worker_config.json"))
            .unwrap();
        assert_eq!(cmd17.args[0], "-javaagent:/opt/rewind-agent-all.jar");
        assert!(!cmd17
            .args
            .iter()
            .any(|a| a.starts_with("-javaagent:") && a.contains("byte-buddy-agent")));

        // 3. Does not duplicate when user already supplied byte-buddy-agent in jvm_args.
        let mut dup_worker = sample_worker(vec!["-javaagent:/custom/byte-buddy-agent-1.14.17.jar"]);
        dup_worker.classpath = cp.clone();
        let cmd_dup = dup_worker
            .build_command(&req21, Path::new("/tmp/run"), Path::new("/tmp/run/.worker_config.json"))
            .unwrap();
        let bb_count = cmd_dup
            .args
            .iter()
            .filter(|a| a.starts_with("-javaagent:") && a.contains("byte-buddy-agent"))
            .count();
        assert_eq!(bb_count, 1);

        // 4. Falls back to JAVA_HOME/release when runtime_version is empty and snapshot.jdk_version is None.
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let fake_jdk = std::env::temp_dir().join(format!(
            "rewind_jdk21_release_{}_{}",
            std::process::id(),
            unique
        ));
        std::fs::create_dir_all(fake_jdk.join("bin")).unwrap();
        std::fs::write(fake_jdk.join("release"), "JAVA_VERSION=\"21.0.4\"\n").unwrap();
        let mut release_worker = sample_worker(Vec::new());
        release_worker.java_exe = fake_jdk.join("bin/java");
        release_worker.classpath = cp;
        let mut req_empty = sample_req();
        req_empty.runtime_version.clear();
        req_empty.snapshot.jdk_version = None;
        let cmd_release = release_worker
            .build_command(&req_empty, Path::new("/tmp/run"), Path::new("/tmp/run/.worker_config.json"))
            .unwrap();
        assert_eq!(cmd_release.args[0], "-javaagent:/opt/rewind-agent-all.jar");
        assert_eq!(
            cmd_release.args[1],
            format!("-javaagent:{}", bb_jar.display())
        );
        let _ = std::fs::remove_dir_all(&fake_jdk);
    }
}
