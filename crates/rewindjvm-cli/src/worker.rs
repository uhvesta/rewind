use anyhow::Result;
use rewind_core::prng::SplitMix64;
use rewind_core::runner::{RunRequest, WorkerAdapter, WorkerCommand};
use std::collections::HashMap;
use std::env;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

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

fn classpath_shuffle_swaps(len: usize, seed: u64) -> Vec<(usize, usize)> {
    let mut swaps = Vec::new();
    if len > 1 {
        let mut rng = SplitMix64::new(seed ^ CLASSPATH_SHUFFLE_SALT);
        for i in (1..len).rev() {
            let j = rng.next_bound((i + 1) as u64) as usize;
            swaps.push((i, j));
        }
    }
    swaps
}

fn permute_classpath_for_seed(
    classpath: &str,
    agent_jar: &Path,
    recorded_agent: Option<&Path>,
    seed: u64,
    inverse: bool,
) -> String {
    let entries: Vec<PathBuf> = env::split_paths(classpath)
        .filter(|p| !p.as_os_str().is_empty())
        .collect();
    if entries.is_empty() {
        return String::new();
    }

    let mut is_agent = Vec::with_capacity(entries.len());
    let mut non_agent = Vec::new();
    for entry in &entries {
        let is_agent_jar = is_agent_entry(entry, agent_jar)
            || recorded_agent.is_some_and(|ra| is_agent_entry(entry, ra));
        if is_agent_jar {
            is_agent.push(true);
        } else {
            is_agent.push(false);
            non_agent.push(entry.clone());
        }
    }

    let swaps = classpath_shuffle_swaps(non_agent.len(), seed);
    if inverse {
        for (i, j) in swaps.into_iter().rev() {
            non_agent.swap(i, j);
        }
    } else {
        for (i, j) in swaps {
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

/// Deterministically shuffle non-agent classpath entries for `seed` while keeping `agent_jar` intact.
pub fn shuffle_classpath_for_seed(classpath: &str, agent_jar: &Path, seed: u64) -> String {
    permute_classpath_for_seed(classpath, agent_jar, None, seed, false)
}

/// Invert [`shuffle_classpath_for_seed`] for `seed`, restoring the original unshuffled classpath
/// order while keeping `agent_jar` (and optional `recorded_agent` alias) intact.
pub fn unshuffle_classpath_for_seed_with_agent(
    classpath: &str,
    agent_jar: &Path,
    recorded_agent: Option<&Path>,
    seed: u64,
) -> String {
    permute_classpath_for_seed(classpath, agent_jar, recorded_agent, seed, true)
}

/// Invert [`shuffle_classpath_for_seed`] for `seed`.
pub fn unshuffle_classpath_for_seed(classpath: &str, agent_jar: &Path, seed: u64) -> String {
    unshuffle_classpath_for_seed_with_agent(classpath, agent_jar, None, seed)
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
    pub classpath_already_shuffled: bool,
}

/// Keep the classpath one quoted token even for spaces, quotes and Windows paths.
pub fn classpath_args(cp: &str, run_dir: &Path) -> Result<Vec<String>> {
    classpath_args_for_jdk(cp, run_dir, None)
}

pub struct TempArgFile {
    path: PathBuf,
    keep: bool,
}

impl TempArgFile {
    pub fn create_in(dir: &Path, content: &str) -> Result<Self> {
        use std::io::Write;
        std::fs::create_dir_all(dir)?;
        let canon_dir = dir.canonicalize()?;
        static ARGFILE_COUNTER: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        for _ in 0..64 {
            let seq = ARGFILE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let time_nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos() as u64);
            let nonce = SplitMix64::new(time_nanos ^ ((pid as u64) << 32) ^ seq).next_u64();
            let candidate = canon_dir.join(format!("rewind-{pid}-{seq}-{nonce:016x}.args"));
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            match opts.open(&candidate) {
                Ok(mut f) => {
                    let guard = Self {
                        path: candidate,
                        keep: false,
                    };
                    f.write_all(content.as_bytes())?;
                    return Ok(guard);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        }
        anyhow::bail!("failed to allocate unique argfile in {}", canon_dir.display())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn persist(mut self) -> PathBuf {
        self.keep = true;
        self.path.clone()
    }
}

impl Drop for TempArgFile {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

static TEMP_ARGFILES: OnceLock<Mutex<Vec<PathBuf>>> = OnceLock::new();

#[cfg(unix)]
extern "C" fn cleanup_temp_argfiles_atexit() {
    if let Some(paths) = TEMP_ARGFILES.get() {
        if let Ok(mut list) = paths.lock() {
            for path in list.drain(..) {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

fn register_temp_argfile_cleanup(path: PathBuf) {
    let list = TEMP_ARGFILES.get_or_init(|| Mutex::new(Vec::new()));
    list.lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(path);
    #[cfg(unix)]
    {
        static ATEXIT_ONCE: std::sync::Once = std::sync::Once::new();
        ATEXIT_ONCE.call_once(|| {
            extern "C" {
                fn atexit(cb: extern "C" fn()) -> std::ffi::c_int;
            }
            unsafe {
                let _ = atexit(cleanup_temp_argfiles_atexit);
            }
        });
    }
}

/// Build `-cp` or `@argfile` arguments for the target JDK release.
///
/// Java 8 does not support `@argfile` (introduced in JEP 223 / Java 9), so JDK <= 8 always
/// passes `-cp <classpath>` directly.
pub fn classpath_args_for_jdk(
    cp: &str,
    run_dir: &Path,
    jdk_major: Option<u16>,
) -> Result<Vec<String>> {
    if jdk_major.is_some_and(|m| m <= 8)
        || (cp.len() <= 8192 && env::split_paths(cp).take(33).count() <= 32)
    {
        return Ok(vec!["-cp".into(), cp.into()]);
    }
    let dir = if run_dir.as_os_str().is_empty() {
        env::temp_dir()
    } else {
        run_dir.to_owned()
    };
    let escaped = cp
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r");
    let content = format!("-cp \"{escaped}\"\n");
    let guard = TempArgFile::create_in(&dir, &content)?;
    let file = guard.persist();
    if run_dir.as_os_str().is_empty() {
        register_temp_argfile_cleanup(file.clone());
    }
    Ok(vec![format!("@{}", file.display())])
}

pub(crate) fn recorded_classpath(arg: &str) -> Option<String> {
    rewind_core::runner::parse_rewind_cp_argfile_token(arg)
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

/// Read `JAVA_VERSION=` (unquoted) directly from `<jdkHome>/release` without spawning `java`.
pub fn read_jdk_release_version_string(java_exe: &Path) -> Option<String> {
    let direct_release = java_exe
        .parent()
        .and_then(|p| p.parent())
        .map(|home| home.join("release"));
    let contents = direct_release
        .and_then(|p| std::fs::read_to_string(p).ok())
        .or_else(|| {
            let canon = std::fs::canonicalize(java_exe).ok()?;
            let release = canon.parent()?.parent()?.join("release");
            std::fs::read_to_string(release).ok()
        })?;
    for line in contents.lines() {
        if let Some(val) = line.trim().strip_prefix("JAVA_VERSION=") {
            let unquoted = val.trim().trim_matches('"').trim_matches('\'').trim();
            if !unquoted.is_empty() {
                return Some(unquoted.to_string());
            }
        }
    }
    None
}

/// Detect the JDK version string by reading `<jdkHome>/release` first (0 subprocesses),
/// falling back to `java -version` only when the `release` file is absent or lacks `JAVA_VERSION=`.
pub fn detect_jdk_version_fast(java_exe: &Path) -> Option<String> {
    if let Some(ver) = read_jdk_release_version_string(java_exe) {
        return Some(ver);
    }
    let out = std::process::Command::new(java_exe)
        .arg("-version")
        .output()
        .ok()?;
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    for line in combined.lines() {
        if let Some(start) = line.find('"') {
            if let Some(end) = line[start + 1..].find('"') {
                let ver = line[start + 1..start + 1 + end].trim();
                if !ver.is_empty() {
                    return Some(ver.to_string());
                }
            }
        }
    }
    None
}

fn read_jdk_release_major_version(java_exe: &Path) -> Option<u16> {
    read_jdk_release_version_string(java_exe)
        .as_deref()
        .and_then(parse_java_major_version)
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

fn mtime_nanos(meta: &std::fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos())
}

fn collect_dir_files_sorted(root: &Path) -> Result<Vec<(String, PathBuf)>> {
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let ft = entry.file_type()?;
            let path = entry.path();
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file() {
                let rel = path
                    .strip_prefix(root)
                    .unwrap_or(&path)
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                files.push((rel, path));
            }
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(files)
}

/// Compute a deterministic SHA-256 hex digest over classpath entries, using a process-global
/// stat cache (`(canonical_or_raw_path, len, mtime_nanos)`) when all entries are regular files.
pub fn stat_cached_classpath_sha256(cp_entries: &[PathBuf]) -> Result<String> {
    const MAX_CACHE_ENTRIES: usize = 128;
    static CP_HASH_CACHE: OnceLock<Mutex<HashMap<Vec<(PathBuf, u64, u128)>, String>>> =
        OnceLock::new();

    let mut all_regular_files = true;
    let mut stat_key = Vec::with_capacity(cp_entries.len());
    let mut resolved_entries = Vec::with_capacity(cp_entries.len());

    for entry in cp_entries {
        let canon = std::fs::canonicalize(entry).unwrap_or_else(|_| entry.clone());
        match std::fs::metadata(entry) {
            Ok(meta) if meta.is_file() => {
                stat_key.push((canon.clone(), meta.len(), mtime_nanos(&meta)));
            }
            _ => {
                all_regular_files = false;
            }
        }
        resolved_entries.push(canon);
    }

    if all_regular_files {
        let cache = CP_HASH_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        if let Some(hit) = cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&stat_key)
            .cloned()
        {
            return Ok(hit);
        }
    }

    let mut manifest = Vec::new();
    for (idx, (entry, canon)) in cp_entries.iter().zip(resolved_entries.iter()).enumerate() {
        manifest.extend_from_slice(&idx.to_le_bytes());
        manifest.extend_from_slice(canon.to_string_lossy().as_bytes());
        manifest.push(0);
        if entry.is_file() {
            let bytes = std::fs::read(entry)?;
            let file_hash = rewind_core::hash::sha256_hex(&bytes);
            manifest.extend_from_slice(b"file\0");
            manifest.extend_from_slice(file_hash.as_bytes());
            manifest.push(0);
        } else if entry.is_dir() {
            manifest.extend_from_slice(b"dir\0");
            for (rel, full) in collect_dir_files_sorted(entry)? {
                let bytes = std::fs::read(&full)?;
                let file_hash = rewind_core::hash::sha256_hex(&bytes);
                manifest.extend_from_slice(rel.as_bytes());
                manifest.push(0);
                manifest.extend_from_slice(file_hash.as_bytes());
                manifest.push(0);
            }
        } else {
            manifest.extend_from_slice(b"missing\0");
        }
    }

    let digest = rewind_core::hash::sha256_hex(&manifest);

    if all_regular_files {
        let cache = CP_HASH_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        let mut map = cache.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= MAX_CACHE_ENTRIES && !map.contains_key(&stat_key) {
            if let Some(evict_key) = map.keys().next().cloned() {
                map.remove(&evict_key);
            }
        }
        map.insert(stat_key, digest.clone());
    }

    Ok(digest)
}

/// Resolve the appropriate JVM AOT/CDS cache flag for `cache_path` and `jdk_major`:
/// `-XX:AOTCache=` on JDK 24+, `-XX:SharedArchiveFile=` on JDK 21..23, and `None` on older/unknown JDKs.
pub fn resolve_aot_cache_flag(cache_path: &Path, jdk_major: Option<u16>) -> Option<String> {
    if cache_path.as_os_str().is_empty() {
        return None;
    }
    let display = cache_path.display().to_string();
    if display.trim().is_empty() {
        return None;
    }
    match jdk_major {
        Some(v) if v >= 24 => Some(format!("-XX:AOTCache={display}")),
        Some(v) if v >= 21 => Some(format!("-XX:SharedArchiveFile={display}")),
        _ => None,
    }
}

fn append_aot_or_cds_cache_arg(
    args: &mut Vec<String>,
    jvm_args: &[String],
    jdk_major: Option<u16>,
) {
    if jvm_args
        .iter()
        .any(|a| a.starts_with("-XX:AOTCache=") || a.starts_with("-XX:SharedArchiveFile="))
    {
        return;
    }
    let cache_env = env::var("REWIND_AOT_CACHE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            env::var("REWIND_CDS_ARCHIVE")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        });
    if let Some(path) = cache_env {
        if let Some(flag) = resolve_aot_cache_flag(Path::new(&path), jdk_major) {
            args.push(flag);
        }
    }
}

fn has_user_tiered_flag(jvm_args: &[String]) -> bool {
    jvm_args.iter().any(|arg| {
        arg.starts_with("-XX:Tiered")
            || arg.starts_with("-XX:+Tiered")
            || arg.starts_with("-XX:-Tiered")
    })
}

fn is_env_truthy(key: &str) -> bool {
    env::var(key)
        .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true"))
}

fn append_env_forwarded_agent_props(
    args: &mut Vec<String>,
    jvm_args: &[String],
    environment: &[(String, String)],
    work_dir: &Path,
) {
    for (env_key, prop_prefix) in [
        ("REWIND_CLASS_SUMMARY_FILE", "-Drewind.classSummaryFile="),
        ("REWIND_TARGET_BCI_SET", "-Drewind.targetBciSet="),
        ("REWIND_JAR_CACHE_DIR", "-Drewind.jarCacheDir="),
    ] {
        if !jvm_args.iter().any(|a| a.starts_with(prop_prefix)) {
            let val = environment
                .iter()
                .rev()
                .find(|(k, _)| k == env_key)
                .map(|(_, v)| v.clone())
                .or_else(|| env::var(env_key).ok());
            if let Some(val) = val {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    let tok = format!("{prop_prefix}{trimmed}");
                    if env_key == "REWIND_CLASS_SUMMARY_FILE" && !work_dir.as_os_str().is_empty() {
                        args.push(crate::agent::resolve_jvm_input_token_against_base(
                            &tok, work_dir,
                        ));
                    } else {
                        args.push(tok);
                    }
                }
            }
        }
    }
    if !jvm_args
        .iter()
        .any(|a| a.starts_with("-Drewind.staticUndoLog="))
        && is_env_truthy("REWIND_STATIC_UNDO_LOG")
    {
        args.push("-Drewind.staticUndoLog=true".to_string());
    }
}

const BYTE_BUDDY_INSTALLER_CLASS: &str = "net.bytebuddy.agent.Installer";
const MAX_BYTE_BUDDY_AGENT_JAR_BYTES: u64 = 16 * 1024 * 1024;

pub(crate) fn is_byte_buddy_agent_jar_name(name: &str) -> bool {
    let jar_name = name.split('=').next().unwrap_or(name);
    jar_name.starts_with("byte-buddy-agent")
        && jar_name.to_ascii_lowercase().ends_with(".jar")
}

fn has_byte_buddy_agent_arg(jvm_args: &[String]) -> bool {
    jvm_args.iter().any(|arg| {
        rewind_core::runner::javaagent_jar_path(arg).is_some_and(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(is_byte_buddy_agent_jar_name)
        })
    })
}

fn verify_byte_buddy_agent_jar(entry: &Path) -> Option<PathBuf> {
    let canon = std::fs::canonicalize(entry).ok()?;
    let meta = std::fs::metadata(&canon).ok()?;
    if !meta.is_file() || meta.len() > MAX_BYTE_BUDDY_AGENT_JAR_BYTES {
        return None;
    }
    let bytes = std::fs::read(&canon).ok()?;
    if bytes.len() as u64 > MAX_BYTE_BUDDY_AGENT_JAR_BYTES {
        return None;
    }
    let entries = rewind_core::artifact_diff::read_zip_entries_with_data(&bytes).ok()?;
    let (_, manifest_bytes) = entries
        .into_iter()
        .find(|(info, _)| info.name.eq_ignore_ascii_case("META-INF/MANIFEST.MF"))?;
    let raw = std::str::from_utf8(&manifest_bytes).ok()?;
    let unwrapped = rewind_core::artifact_diff::unwrap_manifest_text(raw);

    let mut premain_class: Option<&str> = None;
    let mut agent_class: Option<&str> = None;
    let mut saw_header = false;
    for line in unwrapped.lines() {
        if line.trim().is_empty() {
            if saw_header {
                break;
            }
            continue;
        }
        saw_header = true;
        if let Some((name, val)) = line.split_once(':') {
            let header_name = name.trim();
            let header_val = val.trim();
            if header_name.eq_ignore_ascii_case("Premain-Class") {
                if header_val != BYTE_BUDDY_INSTALLER_CLASS {
                    return None;
                }
                premain_class = Some(header_val);
            } else if header_name.eq_ignore_ascii_case("Agent-Class") {
                if header_val != BYTE_BUDDY_INSTALLER_CLASS {
                    return None;
                }
                agent_class = Some(header_val);
            }
        }
    }
    if premain_class.is_none() && agent_class.is_none() {
        return None;
    }
    Some(canon)
}

fn find_byte_buddy_agent_jar(classpath: &str) -> Option<PathBuf> {
    env::split_paths(classpath).find_map(|entry| {
        let matches_name = entry
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(is_byte_buddy_agent_jar_name);
        if matches_name {
            verify_byte_buddy_agent_jar(&entry)
        } else {
            None
        }
    })
}

impl JvmWorker {
    fn build_command_with_argfile(
        &self,
        req: &RunRequest,
        run_dir: &Path,
        allow_argfile: bool,
    ) -> Result<WorkerCommand> {
        let base_cp = if !self.work_dir.as_os_str().is_empty() {
            let raw_entries: Vec<PathBuf> = env::split_paths(&self.classpath)
                .filter(|p| !p.as_os_str().is_empty())
                .collect();
            if raw_entries.iter().any(|p| p.is_relative()) {
                let resolved =
                    crate::agent::resolve_classpath_entries_against_base(&raw_entries, &self.work_dir);
                env::join_paths(&resolved)
                    .map(|os| os.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| self.classpath.clone())
            } else {
                self.classpath.clone()
            }
        } else {
            self.classpath.clone()
        };
        let effective_cp = if req.perturbations.shuffle_classpath && !self.classpath_already_shuffled {
            shuffle_classpath_for_seed(&base_cp, &self.agent_jar, req.seed)
        } else {
            base_cp
        };

        let jdk_major = resolve_jdk_major_version(&self.java_exe, req);
        let mut args = Vec::new();
        args.push(format!("-javaagent:{}", self.agent_jar.display()));
        if jdk_major.is_some_and(|v| v >= 21) && !has_byte_buddy_agent_arg(&self.jvm_args) {
            if let Some(bb_jar) = find_byte_buddy_agent_jar(&effective_cp) {
                args.push(format!("-javaagent:{}", bb_jar.display()));
                args.push("-Drewind.autoByteBuddyAgent=true".to_string());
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
        append_env_forwarded_agent_props(
            &mut args,
            &self.jvm_args,
            &self.environment,
            &self.work_dir,
        );
        if !has_user_tiered_flag(&self.jvm_args) {
            args.push("-XX:TieredStopAtLevel=1".to_string());
        }
        append_aot_or_cds_cache_arg(&mut args, &self.jvm_args, jdk_major);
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
        // Same resolution as run.json/worker config (incl. seeded --tz-chaos/--locale-chaos).
        let tz_owned = rewind_core::prng::perturbation_caps::effective_timezone(
            req.runtime,
            req.seed,
            &req.timezone,
            &req.perturbations,
        );
        let tz = tz_owned.as_str();
        let locale_owned = rewind_core::prng::perturbation_caps::effective_locale(
            req.runtime,
            req.seed,
            &req.locale,
            &req.perturbations,
        );
        let locale = locale_owned.as_str();
        let (lang, country) = rewind_core::sweep_env::posix_locale_language_and_country(locale);
        let pinned_tz = self
            .jvm_args
            .iter()
            .rev()
            .find_map(|a| a.strip_prefix("-Duser.timezone="))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let env_tz = pinned_tz.unwrap_or(tz);
        if !self.jvm_args.iter().any(|a| a.starts_with("-Duser.timezone=")) {
            args.push(format!("-Duser.timezone={tz}"));
        }
        if !self.jvm_args.iter().any(|a| a.starts_with("-Duser.language=")) {
            args.push(format!("-Duser.language={lang}"));
        }
        if !self.jvm_args.iter().any(|a| a.starts_with("-Duser.country=")) {
            args.push(format!("-Duser.country={country}"));
        }
        if !self.work_dir.as_os_str().is_empty() {
            args.extend(crate::agent::resolve_jvm_input_tokens_against_base(
                &self.jvm_args,
                &self.work_dir,
            ));
        } else {
            args.extend(self.jvm_args.iter().cloned());
        }
        if allow_argfile {
            args.extend(classpath_args_for_jdk(&effective_cp, run_dir, jdk_major)?);
        } else {
            args.push("-cp".to_string());
            args.push(effective_cp);
        }
        args.push("dev.rewind.agent.RewindRunner".to_string());

        Ok(WorkerCommand {
            program: self.java_exe.to_string_lossy().into_owned(),
            args,
            env: std::iter::once(("TZ".to_string(), env_tz.to_string()))
                .chain(self.environment.iter().cloned())
                .collect(),
            cwd: Some(self.work_dir.clone()),
        })
    }
}

impl JvmWorker {
    fn build_server_command_with_argfile(
        &self,
        req: &RunRequest,
        run_dir: &Path,
        allow_argfile: bool,
    ) -> Result<Option<WorkerCommand>> {
        // tz/locale chaos launch each seed with its own -Duser.timezone/-Duser.language; a pooled
        // JVM keeps the zone/locale it was started with, so those runs must launch cold.
        if req.perturbations.scrub_env
            || req.perturbations.tz_chaos
            || req.perturbations.locale_chaos
            || req.no_warm_pool
            || is_env_truthy("REWIND_DISABLE_WARM_JVM")
            || is_env_truthy("REWIND_NO_WARM_POOL")
            || env::var("REWIND_WARM_POOL")
                .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false"))
        {
            return Ok(None);
        }
        let mut cmd = self.build_command_with_argfile(req, run_dir, allow_argfile)?;
        if !has_user_tiered_flag(&self.jvm_args) {
            for arg in &mut cmd.args {
                if arg == "-XX:TieredStopAtLevel=1" {
                    *arg = "-XX:+TieredCompilation".to_string();
                    break;
                }
            }
        }
        cmd.args.push("--server".to_string());
        Ok(Some(cmd))
    }
}

impl WorkerAdapter for JvmWorker {
    fn build_command(
        &self,
        req: &RunRequest,
        run_dir: &Path,
        _config_path: &Path,
    ) -> Result<WorkerCommand> {
        self.build_command_with_argfile(req, run_dir, true)
    }

    fn build_server_command(&self, req: &RunRequest) -> Result<Option<WorkerCommand>> {
        self.build_server_command_with_argfile(req, Path::new(""), true)
    }

    /// The exact cold launch (java, agent, jvm args, classpath, env overrides, ambient overrides,
    /// cwd, and inherited `JAVA_TOOL_OPTIONS`/`_JAVA_OPTIONS`/`JDK_JAVA_OPTIONS` refs when not
    /// scrubbed) with any per-process `@argfile` normalized back to `-cp <classpath>`, plus the
    /// warm server launch mode/JIT flags when warm pooling is active. The agent-jar and classpath
    /// contents are already covered by `inputs_hash`.
    fn launch_fingerprint(&self, req: &RunRequest) -> String {
        let Ok(cmd) = self.build_command_with_argfile(req, Path::new(""), false) else {
            return "jvm-launch:unbuildable".to_string();
        };
        let (env_opts_fp, env_opts_uncacheable) =
            rewind_core::runner::jvm_env_options_fingerprint(
                &cmd.env,
                cmd.cwd.as_deref(),
                !req.perturbations.scrub_env,
            );
        let server_fp = match self.build_server_command_with_argfile(req, Path::new(""), false) {
            Ok(Some(server_cmd)) => format!(
                "warm:{}",
                rewind_core::runner::worker_command_fingerprint(&server_cmd, &["jvm-server"])
            ),
            _ => "cold".to_string(),
        };
        let ambient: Vec<String> = rewind_core::runner::ambient_execution_override_entries(req)
            .into_iter()
            .map(|(k, v)| format!("ambient:{k}={v}"))
            .collect();
        let mut extra: Vec<&str> = Vec::with_capacity(3 + ambient.len());
        extra.push("jvm");
        extra.push(server_fp.as_str());
        if !env_opts_fp.is_empty() {
            extra.push(env_opts_fp.as_str());
        }
        for entry in &ambient {
            extra.push(entry.as_str());
        }
        let fp = rewind_core::runner::worker_command_fingerprint(&cmd, &extra);
        if env_opts_uncacheable && !rewind_core::hash::is_uncacheable_inputs_hash(&fp) {
            format!("{}{fp}", rewind_core::hash::UNCACHEABLE_INPUTS_HASH_PREFIX)
        } else {
            fp
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rewind_core::runner::RunMode;
    use rewind_core::schema::{PerturbationConfig, RuntimeKind, StrategyKind};
    use std::sync::Mutex;

    use crate::agent::tests::ENV_LOCK;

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
            classpath_already_shuffled: false,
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
    fn cache_launch_fingerprint_tracks_env_cwd_and_args_but_not_argfile_names() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let req = sample_req();
        let base = sample_worker(vec!["-Xmx256m"]);
        let fp = base.launch_fingerprint(&req);
        assert_eq!(fp, base.launch_fingerprint(&req));

        let mut env = base.clone();
        env.environment = vec![("FOO".to_string(), "1".to_string())];
        let mut cwd = base.clone();
        cwd.work_dir = PathBuf::from("/tmp/other");
        let mut junit = base.clone();
        junit.junit_mode = true;
        let args = sample_worker(vec!["-Xmx512m"]);
        for (label, w) in [("env", env), ("cwd", cwd), ("junit", junit), ("jvm_args", args)] {
            assert_ne!(fp, w.launch_fingerprint(&req), "{label}");
        }

        // Long classpaths go through a per-process @argfile; the fingerprint sees the classpath.
        let mut long = base.clone();
        long.classpath = (0..64)
            .map(|i| format!("/tmp/rewind-fp-test/lib{i}.jar"))
            .collect::<Vec<_>>()
            .join(":");
        let long_fp = long.launch_fingerprint(&req);
        assert_eq!(long_fp, long.launch_fingerprint(&req));
        let mut long2 = long.clone();
        long2.classpath.push_str(":/tmp/rewind-fp-test/extra.jar");
        assert_ne!(long_fp, long2.launch_fingerprint(&req));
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
    fn jvm_worker_launches_seeded_tz_and_locale_chaos_cold() {
        use rewind_core::prng::perturbation_caps::{chaos_locale_for_seed, chaos_timezone_for_seed};
        let worker = sample_worker(vec![]);
        let mut req = sample_req();
        req.perturbations.tz_chaos = true;
        req.perturbations.locale_chaos = true;
        let cmd = worker
            .build_command(&req, Path::new("/tmp/run"), Path::new("/tmp/run/.worker_config.json"))
            .unwrap();
        let zone = chaos_timezone_for_seed(req.seed);
        let (lang, country) = chaos_locale_for_seed(req.seed).split_once('-').unwrap();
        assert!(cmd.args.contains(&format!("-Duser.timezone={zone}")), "{:?}", cmd.args);
        assert!(cmd.args.contains(&format!("-Duser.language={lang}")));
        assert!(cmd.args.contains(&format!("-Duser.country={country}")));
        assert_eq!(cmd.env, vec![("TZ".to_string(), zone.to_string())]);
        assert!(
            worker.build_server_command(&req).unwrap().is_none(),
            "a pooled JVM keeps its launch zone/locale, so chaos runs must launch cold"
        );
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
        let _guard = EnvVarGuard::new(&[
            "REWIND_DISABLE_WARM_JVM",
            "REWIND_NO_WARM_POOL",
            "REWIND_WARM_POOL",
        ]);
        env::remove_var("REWIND_DISABLE_WARM_JVM");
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
            classpath_already_shuffled: false,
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

    fn build_stored_jar(entries: &[(&str, &[u8])]) -> Vec<u8> {
        struct CdEntry {
            name: Vec<u8>,
            crc: u32,
            size: u32,
            offset: u32,
        }
        let mut out = Vec::new();
        let mut cd_entries = Vec::with_capacity(entries.len());
        for &(name, data) in entries {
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
            cd_entries.push(CdEntry {
                name: name_bytes.to_vec(),
                crc,
                size,
                offset,
            });
        }
        let cd_offset = out.len() as u32;
        for entry in &cd_entries {
            out.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&entry.crc.to_le_bytes());
            out.extend_from_slice(&entry.size.to_le_bytes());
            out.extend_from_slice(&entry.size.to_le_bytes());
            out.extend_from_slice(&(entry.name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&entry.offset.to_le_bytes());
            out.extend_from_slice(&entry.name);
        }
        let cd_size = (out.len() as u32) - cd_offset;
        let count = cd_entries.len() as u16;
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

    #[test]
    fn jvm_worker_auto_forwards_byte_buddy_agent_on_jdk_21_plus_only_without_duplicates() {
        let jar_dir = crate::agent::tests::TestTempDir::new("bb-agent-valid");
        let bb_jar = jar_dir.path().join("byte-buddy-agent-1.14.17.jar");
        let jar_bytes = build_stored_jar(&[(
            "META-INF/MANIFEST.MF",
            b"Manifest-Version: 1.0\r\nPremain-Class: net.bytebuddy.agent.Installer\r\n",
        )]);
        std::fs::write(&bb_jar, jar_bytes).unwrap();
        let bb_canon = std::fs::canonicalize(&bb_jar).unwrap();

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
            format!("-javaagent:{}", bb_canon.display())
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
            format!("-javaagent:{}", bb_canon.display())
        );
        let _ = std::fs::remove_dir_all(&fake_jdk);
    }

    #[test]
    fn byte_buddy_agent_rejects_missing_directory_spoofed_manifest_and_non_zip() {
        let dir = crate::agent::tests::TestTempDir::new("bb-agent-sec");
        let root = dir.path();

        // (a) Non-existent jar is rejected.
        let missing = root.join("byte-buddy-agent-1.14.17.jar");
        assert_eq!(verify_byte_buddy_agent_jar(&missing), None);
        assert_eq!(
            find_byte_buddy_agent_jar(&missing.to_string_lossy()),
            None
        );

        // (b) Directory named byte-buddy-agent-dir.jar is rejected.
        let dir_jar = root.join("byte-buddy-agent-dir.jar");
        std::fs::create_dir_all(&dir_jar).unwrap();
        assert_eq!(verify_byte_buddy_agent_jar(&dir_jar), None);

        // (c) Spoofed Premain-Class is rejected.
        let spoof_premain = root.join("byte-buddy-agent-spoof1.jar");
        std::fs::write(
            &spoof_premain,
            build_stored_jar(&[(
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nPremain-Class: com.evil.Backdoor\r\n",
            )]),
        )
        .unwrap();
        assert_eq!(verify_byte_buddy_agent_jar(&spoof_premain), None);

        // (d) Valid Agent-Class paired with spoofed Premain-Class is rejected.
        let spoof_mixed = root.join("byte-buddy-agent-spoof2.jar");
        std::fs::write(
            &spoof_mixed,
            build_stored_jar(&[(
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nAgent-Class: net.bytebuddy.agent.Installer\r\nPremain-Class: com.evil.Backdoor\r\n",
            )]),
        )
        .unwrap();
        assert_eq!(verify_byte_buddy_agent_jar(&spoof_mixed), None);

        // (e) JAR missing META-INF/MANIFEST.MF is rejected.
        let no_manifest = root.join("byte-buddy-agent-nomf.jar");
        std::fs::write(
            &no_manifest,
            build_stored_jar(&[("net/bytebuddy/agent/Installer.class", b"classbytes")]),
        )
        .unwrap();
        assert_eq!(verify_byte_buddy_agent_jar(&no_manifest), None);

        // (f) Non-ZIP garbage bytes are rejected.
        let non_zip = root.join("byte-buddy-agent-garbage.jar");
        std::fs::write(&non_zip, b"not a zip archive at all").unwrap();
        assert_eq!(verify_byte_buddy_agent_jar(&non_zip), None);

        // (g) Valid JAR with Agent-Class: net.bytebuddy.agent.Installer is accepted and returns canonical path.
        let valid_agent_class = root.join("byte-buddy-agent-valid-ac.jar");
        std::fs::write(
            &valid_agent_class,
            build_stored_jar(&[(
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nAgent-Class: net.bytebuddy.agent.Installer\r\n",
            )]),
        )
        .unwrap();
        let expected_canon = std::fs::canonicalize(&valid_agent_class).unwrap();
        assert_eq!(
            verify_byte_buddy_agent_jar(&valid_agent_class),
            Some(expected_canon.clone())
        );
        let cp = env::join_paths([
            missing.as_path(),
            spoof_premain.as_path(),
            valid_agent_class.as_path(),
        ])
        .unwrap()
        .to_string_lossy()
        .into_owned();
        assert_eq!(find_byte_buddy_agent_jar(&cp), Some(expected_canon));
    }

    #[test]
    fn temp_argfile_creates_atomically_and_removes_on_drop() {
        let dir = crate::agent::tests::TestTempDir::new("temp-argfile");
        let path = {
            let guard = TempArgFile::create_in(dir.path(), "-cp \"a:b\"\n").unwrap();
            let p = guard.path().to_path_buf();
            assert!(p.is_file());
            assert_eq!(std::fs::read_to_string(&p).unwrap(), "-cp \"a:b\"\n");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600);
            }
            p
        };
        assert!(!path.exists(), "TempArgFile must remove file on Drop");

        let persisted_guard = TempArgFile::create_in(dir.path(), "-cp \"c:d\"\n").unwrap();
        let persisted_path = persisted_guard.persist();
        assert!(persisted_path.is_file());
        assert_eq!(
            std::fs::read_to_string(&persisted_path).unwrap(),
            "-cp \"c:d\"\n"
        );
    }

    #[test]
    fn classpath_args_for_jdk_uses_unique_names_and_launch_fingerprint_creates_no_temp_files() {
        let dir = crate::agent::tests::TestTempDir::new("argfile-unique");
        let long_cp = (0..64)
            .map(|i| format!("/tmp/rewind-arg-test/lib{i}.jar"))
            .collect::<Vec<_>>()
            .join(if cfg!(windows) { ";" } else { ":" });

        let a1 = classpath_args_for_jdk(&long_cp, dir.path(), Some(21)).unwrap();
        let a2 = classpath_args_for_jdk(&long_cp, dir.path(), Some(21)).unwrap();
        assert_eq!(a1.len(), 1);
        assert_eq!(a2.len(), 1);
        assert_ne!(a1[0], a2[0], "distinct calls must allocate distinct argfiles");
        assert!(a1[0].starts_with('@') && a1[0].contains("rewind-") && a1[0].ends_with(".args"));
        assert!(a2[0].starts_with('@') && a2[0].contains("rewind-") && a2[0].ends_with(".args"));
        assert_eq!(recorded_classpath(&a1[0]), Some(long_cp.clone()));
        assert_eq!(recorded_classpath(&a2[0]), Some(long_cp.clone()));

        let list_own_argfiles = || -> std::collections::BTreeSet<PathBuf> {
            let prefix = format!("rewind-{}-", std::process::id());
            std::fs::read_dir(env::temp_dir())
                .unwrap()
                .filter_map(|e| e.ok().map(|de| de.path()))
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with(&prefix) && n.ends_with(".args"))
                })
                .collect()
        };

        let before = list_own_argfiles();
        let mut worker = sample_worker(vec!["-Xmx256m"]);
        worker.classpath = long_cp;
        let req = sample_req();
        let fp1 = worker.launch_fingerprint(&req);
        let fp2 = worker.launch_fingerprint(&req);
        assert_eq!(fp1, fp2);
        let after = list_own_argfiles();
        assert_eq!(
            before, after,
            "launch_fingerprint must not create argfiles in temp_dir"
        );
    }

    #[test]
    fn build_server_command_uses_tiered_compilation_and_respects_disable_warm_jvm() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvVarGuard::new(&[
            "REWIND_DISABLE_WARM_JVM",
            "REWIND_NO_WARM_POOL",
            "REWIND_WARM_POOL",
        ]);
        env::remove_var("REWIND_DISABLE_WARM_JVM");
        env::remove_var("REWIND_NO_WARM_POOL");
        env::remove_var("REWIND_WARM_POOL");

        let req = sample_req();
        let default_worker = sample_worker(vec![]);
        let server_cmd = default_worker.build_server_command(&req).unwrap().unwrap();
        assert!(server_cmd
            .args
            .contains(&"-XX:+TieredCompilation".to_string()));
        assert!(!server_cmd
            .args
            .contains(&"-XX:TieredStopAtLevel=1".to_string()));
        assert_eq!(server_cmd.args.last().unwrap(), "--server");

        // User-supplied tiered flag must be preserved rather than replaced.
        let custom_worker = sample_worker(vec!["-XX:TieredStopAtLevel=1"]);
        let custom_cmd = custom_worker.build_server_command(&req).unwrap().unwrap();
        assert!(custom_cmd
            .args
            .contains(&"-XX:TieredStopAtLevel=1".to_string()));
        assert!(!custom_cmd
            .args
            .contains(&"-XX:+TieredCompilation".to_string()));

        // REWIND_DISABLE_WARM_JVM disables warm pooling.
        for val in ["1", "true", "TRUE"] {
            env::set_var("REWIND_DISABLE_WARM_JVM", val);
            assert!(default_worker.build_server_command(&req).unwrap().is_none());
        }
    }

    #[test]
    fn detect_jdk_version_fast_reads_release_file_without_invoking_java() {
        let dir = crate::agent::tests::TestTempDir::new("jdk-release-fast");
        let java_exe = dir.path().join("bin").join("java");
        std::fs::create_dir_all(java_exe.parent().unwrap()).unwrap();
        // Write a failing stub script to prove java -version is NOT executed when release exists.
        std::fs::write(&java_exe, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::write(
            dir.path().join("release"),
            "IMPLEMENTOR=\"Eclipse Adoptium\"\nJAVA_VERSION=\"21.0.5\"\n",
        )
        .unwrap();

        assert_eq!(
            read_jdk_release_version_string(&java_exe).as_deref(),
            Some("21.0.5")
        );
        assert_eq!(
            detect_jdk_version_fast(&java_exe).as_deref(),
            Some("21.0.5")
        );
    }

    #[test]
    fn stat_cached_classpath_sha256_hits_cache_and_invalidates_on_change() {
        let dir = crate::agent::tests::TestTempDir::new("stat-cp-sha");
        let jar_a = dir.path().join("a.jar");
        let jar_b = dir.path().join("b.jar");
        std::fs::write(&jar_a, b"PK\x03\x04jar-a-v1").unwrap();
        std::fs::write(&jar_b, b"PK\x03\x04jar-b-v1").unwrap();

        let cp = vec![jar_a.clone(), jar_b.clone()];
        let h1 = stat_cached_classpath_sha256(&cp).unwrap();
        let h2 = stat_cached_classpath_sha256(&cp).unwrap();
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 64);

        // Mutating a JAR's content/length invalidates the stat key and changes the hash.
        std::fs::write(&jar_a, b"PK\x03\x04jar-a-v2-updated-content").unwrap();
        let h3 = stat_cached_classpath_sha256(&cp).unwrap();
        assert_ne!(h1, h3);

        // Directory entries also hash deterministically and reflect child changes.
        let classes_dir = dir.path().join("classes");
        std::fs::create_dir_all(classes_dir.join("pkg")).unwrap();
        let cls = classes_dir.join("pkg").join("Foo.class");
        std::fs::write(&cls, b"\xCA\xFE\xBA\xBEv1").unwrap();
        let cp_with_dir = vec![classes_dir.clone(), jar_b];
        let d1 = stat_cached_classpath_sha256(&cp_with_dir).unwrap();
        let d2 = stat_cached_classpath_sha256(&cp_with_dir).unwrap();
        assert_eq!(d1, d2);
        std::fs::write(&cls, b"\xCA\xFE\xBA\xBEv2-modified").unwrap();
        let d3 = stat_cached_classpath_sha256(&cp_with_dir).unwrap();
        assert_ne!(d1, d3);
    }

    #[test]
    fn resolve_aot_cache_flag_matches_jdk_major_version() {
        let cache = Path::new("/tmp/app.aot");
        assert_eq!(
            resolve_aot_cache_flag(cache, Some(24)).as_deref(),
            Some("-XX:AOTCache=/tmp/app.aot")
        );
        assert_eq!(
            resolve_aot_cache_flag(cache, Some(25)).as_deref(),
            Some("-XX:AOTCache=/tmp/app.aot")
        );
        assert_eq!(
            resolve_aot_cache_flag(cache, Some(21)).as_deref(),
            Some("-XX:SharedArchiveFile=/tmp/app.aot")
        );
        assert_eq!(resolve_aot_cache_flag(cache, Some(17)), None);
        assert_eq!(resolve_aot_cache_flag(cache, None), None);
    }

    #[test]
    fn build_command_forwards_wave2b_env_props_and_respects_overrides() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvVarGuard::new(&[
            "REWIND_CLASS_SUMMARY_FILE",
            "REWIND_TARGET_BCI_SET",
            "REWIND_STATIC_UNDO_LOG",
            "REWIND_JAR_CACHE_DIR",
            "REWIND_AOT_CACHE",
            "REWIND_CDS_ARCHIVE",
        ]);
        env::set_var("REWIND_CLASS_SUMMARY_FILE", "/tmp/summaries.bin");
        env::set_var("REWIND_TARGET_BCI_SET", "Foo#bar:12,18");
        env::set_var("REWIND_STATIC_UNDO_LOG", "1");
        env::set_var("REWIND_JAR_CACHE_DIR", "/tmp/jar-cache");
        env::set_var("REWIND_AOT_CACHE", "/tmp/app.aot");
        env::remove_var("REWIND_CDS_ARCHIVE");

        let mut req24 = sample_req();
        req24.runtime_version = "24.0.1".to_string();

        let worker = sample_worker(vec![]);
        let cmd = worker
            .build_command(&req24, Path::new("/tmp/run"), Path::new("/tmp/run/.worker_config.json"))
            .unwrap();
        assert!(cmd
            .args
            .contains(&"-Drewind.classSummaryFile=/tmp/summaries.bin".to_string()));
        assert!(cmd
            .args
            .contains(&"-Drewind.targetBciSet=Foo#bar:12,18".to_string()));
        assert!(cmd
            .args
            .contains(&"-Drewind.staticUndoLog=true".to_string()));
        assert!(cmd
            .args
            .contains(&"-Drewind.jarCacheDir=/tmp/jar-cache".to_string()));
        assert!(cmd
            .args
            .contains(&"-XX:AOTCache=/tmp/app.aot".to_string()));

        // Existing jvm_args must not be duplicated or overridden.
        let override_worker = sample_worker(vec![
            "-Drewind.classSummaryFile=/custom/sum.bin",
            "-Drewind.targetBciSet=Custom#m:1",
            "-Drewind.staticUndoLog=false",
            "-Drewind.jarCacheDir=/custom/cache",
            "-XX:AOTCache=/custom/app.aot",
        ]);
        let override_cmd = override_worker
            .build_command(&req24, Path::new("/tmp/run"), Path::new("/tmp/run/.worker_config.json"))
            .unwrap();
        assert!(!override_cmd
            .args
            .contains(&"-Drewind.classSummaryFile=/tmp/summaries.bin".to_string()));
        assert!(!override_cmd
            .args
            .contains(&"-Drewind.targetBciSet=Foo#bar:12,18".to_string()));
        assert!(!override_cmd
            .args
            .contains(&"-Drewind.staticUndoLog=true".to_string()));
        assert!(!override_cmd
            .args
            .contains(&"-Drewind.jarCacheDir=/tmp/jar-cache".to_string()));
        assert!(!override_cmd
            .args
            .contains(&"-XX:AOTCache=/tmp/app.aot".to_string()));
    }

    #[test]
    fn unshuffle_and_classpath_already_shuffled_prevent_double_shuffling() {
        let agent = PathBuf::from("/opt/rewind-agent-all.jar");
        let orig_cp = env::join_paths([
            Path::new("/tmp/one.jar"),
            Path::new("/tmp/two.jar"),
            Path::new("/tmp/three.jar"),
            Path::new("/tmp/four.jar"),
            agent.as_path(),
        ])
        .unwrap()
        .to_string_lossy()
        .into_owned();

        for seed in [0_u64, 1, 7, 42, 999] {
            let shuffled = shuffle_classpath_for_seed(&orig_cp, &agent, seed);
            let recovered = unshuffle_classpath_for_seed(&shuffled, &agent, seed);
            assert_eq!(recovered, orig_cp, "seed={seed}");
        }

        let shuffled_7 = shuffle_classpath_for_seed(&orig_cp, &agent, 7);
        let worker_marked = JvmWorker {
            java_exe: PathBuf::from("/usr/bin/java"),
            agent_jar: agent,
            classpath: shuffled_7.clone(),
            jvm_args: Vec::new(),
            environment: Vec::new(),
            junit_mode: false,
            work_dir: PathBuf::from("/tmp/proj"),
            classpath_already_shuffled: true,
        };
        let mut req = sample_req();
        req.seed = 7;
        req.perturbations.shuffle_classpath = true;
        let cmd = worker_marked
            .build_command(&req, Path::new("/tmp/run"), Path::new("/tmp/run/.worker_config.json"))
            .unwrap();
        let cp_idx = cmd.args.iter().position(|a| a == "-cp").unwrap() + 1;
        assert_eq!(cmd.args[cp_idx], shuffled_7);
    }

    #[test]
    fn jvm_worker_launch_fingerprint_includes_ambient_execution_overrides() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvVarGuard::new(&[
            "REWIND_CLOCK_EPOCH_NS",
            "REWIND_QUEUE_DELAY_MS",
            "REWIND_SLEEP_SCALE",
        ]);
        env::remove_var("REWIND_CLOCK_EPOCH_NS");
        env::remove_var("REWIND_QUEUE_DELAY_MS");
        env::remove_var("REWIND_SLEEP_SCALE");

        let worker = sample_worker(vec![]);
        let req = sample_req();
        let base_fp = worker.launch_fingerprint(&req);

        env::set_var("REWIND_CLOCK_EPOCH_NS", "1750000000000000");
        assert_ne!(worker.launch_fingerprint(&req), base_fp);
        env::remove_var("REWIND_CLOCK_EPOCH_NS");

        env::set_var("REWIND_QUEUE_DELAY_MS", "20");
        assert_ne!(worker.launch_fingerprint(&req), base_fp);
    }

    #[test]
    fn jvm_worker_strips_posix_locale_codeset_and_modifier_and_honors_pinned_timezone() {
        let worker = sample_worker(vec![]);
        for (locale, expected_lang, expected_country) in [
            ("tr_TR.UTF-8", "tr", "TR"),
            ("de_DE.UTF-8@euro", "de", "DE"),
            ("en_US@POSIX", "en", "US"),
            ("C.UTF-8", "", ""),
            ("POSIX", "", ""),
        ] {
            let mut req = sample_req();
            req.locale = locale.to_string();
            let cmd = worker
                .build_command(&req, Path::new("/tmp/run"), Path::new("/tmp/run/.worker_config.json"))
                .unwrap();
            assert!(
                cmd.args.contains(&format!("-Duser.language={expected_lang}")),
                "locale={locale} args={:?}",
                cmd.args
            );
            assert!(
                cmd.args.contains(&format!("-Duser.country={expected_country}")),
                "locale={locale} args={:?}",
                cmd.args
            );
            assert_eq!(cmd.env, vec![("TZ".to_string(), "UTC".to_string())]);
        }

        let pinned_worker = sample_worker(vec![
            "-Duser.timezone=Europe/Paris",
            "-Duser.language=fr",
            "-Duser.country=FR",
        ]);
        let mut dst_req = sample_req();
        dst_req.timezone = rewind_core::prng::perturbation_caps::DST_TIMEZONE.to_string();
        dst_req.perturbations.clock_epoch = Some(rewind_core::schema::ClockEpoch::Dst);
        let pinned_cmd = pinned_worker
            .build_command(&dst_req, Path::new("/tmp/run"), Path::new("/tmp/run/.worker_config.json"))
            .unwrap();
        assert!(pinned_cmd.args.contains(&"-Duser.timezone=Europe/Paris".to_string()));
        assert!(!pinned_cmd
            .args
            .contains(&format!("-Duser.timezone={}", rewind_core::prng::perturbation_caps::DST_TIMEZONE)));
        assert_eq!(
            pinned_cmd.env,
            vec![("TZ".to_string(), "Europe/Paris".to_string())]
        );
    }

    #[test]
    fn jvm_worker_launch_fingerprint_separates_warm_and_cold_modes_without_temp_files() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvVarGuard::new(&[
            "REWIND_DISABLE_WARM_JVM",
            "REWIND_NO_WARM_POOL",
            "REWIND_WARM_POOL",
        ]);
        env::remove_var("REWIND_DISABLE_WARM_JVM");
        env::remove_var("REWIND_NO_WARM_POOL");
        env::remove_var("REWIND_WARM_POOL");

        let worker = sample_worker(vec!["-Xmx256m"]);
        let mut warm_req = sample_req();
        warm_req.no_warm_pool = false;
        let mut cold_req = sample_req();
        cold_req.no_warm_pool = true;

        let fp_warm = worker.launch_fingerprint(&warm_req);
        let fp_cold = worker.launch_fingerprint(&cold_req);
        assert_ne!(
            fp_warm, fp_cold,
            "warm and cold/--no-warm-pool JVM runs must have distinct launch fingerprints"
        );
    }

    #[test]
    fn o_rust_08_jvm_worker_resolves_relative_classpath_entries_against_work_dir() {
        let dir = crate::agent::tests::TestTempDir::new("worker-rel-cp");
        let work_dir = dir.path().join("subproject");
        std::fs::create_dir_all(&work_dir).unwrap();
        let mut worker = sample_worker(vec![]);
        worker.work_dir = work_dir.clone();
        worker.classpath = format!("libs/a.jar{sep}classes", sep = if cfg!(windows) { ";" } else { ":" });

        let req = sample_req();
        let cmd = worker
            .build_command(&req, dir.path(), &dir.path().join(".worker_config.json"))
            .unwrap();
        let cp_idx = cmd.args.iter().position(|a| a == "-cp").unwrap() + 1;
        let cp_entries: Vec<PathBuf> = env::split_paths(&cmd.args[cp_idx]).collect();
        assert_eq!(
            cp_entries,
            vec![work_dir.join("libs/a.jar"), work_dir.join("classes")]
        );
    }

    #[test]
    fn q_rust_02_jvm_worker_resolves_non_rewind_argfile_and_tracks_content_in_fingerprint() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = crate::agent::tests::TestTempDir::new("worker-argfile");
        let work_dir = dir.path().join("subproject");
        std::fs::create_dir_all(&work_dir).unwrap();
        let argfile = work_dir.join("options.args");
        std::fs::write(&argfile, "-Xmx256m\n").unwrap();

        let mut worker = sample_worker(vec!["@options.args"]);
        worker.work_dir = work_dir.clone();

        let req = sample_req();
        let cmd = worker
            .build_command(&req, dir.path(), &dir.path().join(".worker_config.json"))
            .unwrap();
        let expected_token = format!("@{}", argfile.display());
        assert!(cmd.args.contains(&expected_token), "{:?}", cmd.args);

        let fp1 = worker.launch_fingerprint(&req);
        std::fs::write(&argfile, "-Xmx512m\n").unwrap();
        let fp2 = worker.launch_fingerprint(&req);
        assert_ne!(
            fp1, fp2,
            "mutating resolved @argfile contents must invalidate JvmWorker launch_fingerprint"
        );
    }

    #[test]
    fn s_rust_02_jvm_worker_resolves_additional_javaagent_and_tracks_jar_contents() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = crate::agent::tests::TestTempDir::new("worker-extra-javaagent");
        let work_dir = dir.path().join("subproject");
        let agent_jar = dir.path().join("rewind-agent-all.jar");
        let extra_agent = work_dir.join("agents/custom.jar");
        std::fs::create_dir_all(extra_agent.parent().unwrap()).unwrap();
        std::fs::write(&agent_jar, b"PK\x03\x04rewind-agent").unwrap();
        std::fs::write(&extra_agent, b"PK\x03\x04extra-v1").unwrap();

        let mut worker = sample_worker(vec!["-javaagent:agents/custom.jar=mode=1"]);
        worker.agent_jar = agent_jar;
        worker.work_dir = work_dir;

        let req = sample_req();
        let cmd = worker
            .build_command(&req, dir.path(), &dir.path().join(".worker_config.json"))
            .unwrap();
        let expected_token = format!("-javaagent:{}=mode=1", extra_agent.display());
        assert!(cmd.args.contains(&expected_token), "{:?}", cmd.args);

        let fp1 = worker.launch_fingerprint(&req);
        assert!(!rewind_core::hash::is_uncacheable_inputs_hash(&fp1));

        std::fs::write(&extra_agent, b"PK\x03\x04extra-v2").unwrap();
        let fp2 = worker.launch_fingerprint(&req);
        assert!(!rewind_core::hash::is_uncacheable_inputs_hash(&fp2));
        assert_ne!(
            fp1, fp2,
            "mutating additional -javaagent JAR contents must invalidate JvmWorker launch_fingerprint"
        );

        std::fs::remove_file(&extra_agent).unwrap();
        let fp_missing = worker.launch_fingerprint(&req);
        assert!(rewind_core::hash::is_uncacheable_inputs_hash(&fp_missing));
    }

    #[test]
    fn t_rust_01_jvm_worker_resolves_class_summary_file_from_arg_and_env_and_tracks_contents() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvVarGuard::new(&["REWIND_CLASS_SUMMARY_FILE"]);
        env::remove_var("REWIND_CLASS_SUMMARY_FILE");

        let dir = crate::agent::tests::TestTempDir::new("worker-class-summary");
        let work_dir = dir.path().join("subproject");
        let agent_jar = dir.path().join("rewind-agent-all.jar");
        let summary_file = work_dir.join("summaries/app.bin");
        std::fs::create_dir_all(summary_file.parent().unwrap()).unwrap();
        std::fs::write(&agent_jar, b"PK\x03\x04rewind-agent").unwrap();
        std::fs::write(&summary_file, b"SUMMARY-v1").unwrap();

        let mut worker = sample_worker(vec!["-Drewind.classSummaryFile=summaries/app.bin"]);
        worker.agent_jar = agent_jar.clone();
        worker.work_dir = work_dir.clone();

        let req = sample_req();
        let cmd = worker
            .build_command(&req, dir.path(), &dir.path().join(".worker_config.json"))
            .unwrap();
        let expected_token = format!("-Drewind.classSummaryFile={}", summary_file.display());
        assert!(cmd.args.contains(&expected_token), "{:?}", cmd.args);

        let fp1 = worker.launch_fingerprint(&req);
        assert!(!rewind_core::hash::is_uncacheable_inputs_hash(&fp1));

        std::fs::write(&summary_file, b"SUMMARY-v2").unwrap();
        let fp2 = worker.launch_fingerprint(&req);
        assert_ne!(fp1, fp2);

        // Relative REWIND_CLASS_SUMMARY_FILE env var also resolves against work_dir and tracks contents.
        env::set_var("REWIND_CLASS_SUMMARY_FILE", "summaries/app.bin");
        let mut env_worker = sample_worker(vec![]);
        env_worker.agent_jar = agent_jar;
        env_worker.work_dir = work_dir;
        let env_cmd = env_worker
            .build_command(&req, dir.path(), &dir.path().join(".worker_config.json"))
            .unwrap();
        assert!(env_cmd.args.contains(&expected_token), "{:?}", env_cmd.args);
        let env_fp1 = env_worker.launch_fingerprint(&req);
        assert!(!rewind_core::hash::is_uncacheable_inputs_hash(&env_fp1));
        std::fs::write(&summary_file, b"SUMMARY-v3").unwrap();
        let env_fp2 = env_worker.launch_fingerprint(&req);
        assert_ne!(env_fp1, env_fp2);

        std::fs::remove_file(&summary_file).unwrap();
        assert!(rewind_core::hash::is_uncacheable_inputs_hash(
            &worker.launch_fingerprint(&req)
        ));
        assert!(rewind_core::hash::is_uncacheable_inputs_hash(
            &env_worker.launch_fingerprint(&req)
        ));
    }

    #[test]
    fn u_rust_02_u_rust_03_jvm_worker_tracks_bootclasspath_agentpath_and_argfile_agents_in_fingerprint() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvVarGuard::new(&["JAVA_TOOL_OPTIONS", "_JAVA_OPTIONS", "JDK_JAVA_OPTIONS"]);
        for k in ["JAVA_TOOL_OPTIONS", "_JAVA_OPTIONS", "JDK_JAVA_OPTIONS"] {
            env::remove_var(k);
        }

        let dir = crate::agent::tests::TestTempDir::new("worker-u-rust-02-03");
        let work_dir = dir.path().join("subproject");
        let agent_jar = dir.path().join("rewind-agent-all.jar");
        let boot_jar = work_dir.join("boot/extra.jar");
        let native_lib = work_dir.join("native/agent.so");
        let argfile_agent = work_dir.join("agents/from-argfile.jar");
        std::fs::create_dir_all(boot_jar.parent().unwrap()).unwrap();
        std::fs::create_dir_all(native_lib.parent().unwrap()).unwrap();
        std::fs::create_dir_all(argfile_agent.parent().unwrap()).unwrap();
        std::fs::write(&agent_jar, b"PK\x03\x04rewind").unwrap();
        std::fs::write(&boot_jar, b"PK\x03\x04boot-v1").unwrap();
        std::fs::write(&native_lib, b"ELF-v1").unwrap();
        std::fs::write(&argfile_agent, b"PK\x03\x04argagent-v1").unwrap();

        let argfile = work_dir.join("opts.args");
        std::fs::write(&argfile, "-javaagent:agents/from-argfile.jar=x=1\n").unwrap();

        let mut worker = sample_worker(vec![
            "-Xbootclasspath/a:boot/extra.jar",
            "-agentpath:native/agent.so=dbg",
            "@opts.args",
        ]);
        worker.agent_jar = agent_jar;
        worker.work_dir = work_dir;

        let req = sample_req();
        let cmd = worker
            .build_command(&req, dir.path(), &dir.path().join(".worker_config.json"))
            .unwrap();
        assert!(cmd
            .args
            .contains(&format!("-Xbootclasspath/a:{}", boot_jar.display())));
        assert!(cmd
            .args
            .contains(&format!("-agentpath:{}=dbg", native_lib.display())));

        let fp1 = worker.launch_fingerprint(&req);
        assert!(!rewind_core::hash::is_uncacheable_inputs_hash(&fp1));

        std::fs::write(&boot_jar, b"PK\x03\x04boot-v2").unwrap();
        let fp2 = worker.launch_fingerprint(&req);
        assert_ne!(fp1, fp2);

        std::fs::write(&native_lib, b"ELF-v2").unwrap();
        let fp3 = worker.launch_fingerprint(&req);
        assert_ne!(fp2, fp3);

        std::fs::write(&argfile_agent, b"PK\x03\x04argagent-v2").unwrap();
        let fp4 = worker.launch_fingerprint(&req);
        assert_ne!(fp3, fp4);
    }

    #[test]
    fn u_rust_04_jvm_worker_launch_fingerprint_tracks_inherited_java_tool_options_and_respects_scrub_env() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvVarGuard::new(&["JAVA_TOOL_OPTIONS", "_JAVA_OPTIONS", "JDK_JAVA_OPTIONS"]);
        for k in ["JAVA_TOOL_OPTIONS", "_JAVA_OPTIONS", "JDK_JAVA_OPTIONS"] {
            env::remove_var(k);
        }

        let dir = crate::agent::tests::TestTempDir::new("worker-u-rust-04");
        let work_dir = dir.path().join("subproject");
        let agent_jar = dir.path().join("rewind-agent-all.jar");
        let tool_agent = work_dir.join("agents/tool.jar");
        let boot_jar = work_dir.join("boot/env.jar");
        let jdk_args = work_dir.join("jdk_env.args");
        let nested_agent = work_dir.join("agents/nested.jar");
        std::fs::create_dir_all(tool_agent.parent().unwrap()).unwrap();
        std::fs::create_dir_all(boot_jar.parent().unwrap()).unwrap();
        std::fs::write(&agent_jar, b"PK\x03\x04rewind").unwrap();
        std::fs::write(&tool_agent, b"PK\x03\x04tool-v1").unwrap();
        std::fs::write(&boot_jar, b"PK\x03\x04boot-v1").unwrap();
        std::fs::write(&nested_agent, b"PK\x03\x04nested-v1").unwrap();
        std::fs::write(&jdk_args, "-javaagent:agents/nested.jar\n").unwrap();

        env::set_var("JAVA_TOOL_OPTIONS", "-javaagent:agents/tool.jar=fast");
        env::set_var("_JAVA_OPTIONS", "-Xbootclasspath/a:boot/env.jar");
        env::set_var("JDK_JAVA_OPTIONS", "@jdk_env.args");

        let mut worker = sample_worker(vec![]);
        worker.agent_jar = agent_jar;
        worker.work_dir = work_dir;

        let req = sample_req();
        let fp1 = worker.launch_fingerprint(&req);
        assert!(!rewind_core::hash::is_uncacheable_inputs_hash(&fp1));

        std::fs::write(&tool_agent, b"PK\x03\x04tool-v2").unwrap();
        let fp2 = worker.launch_fingerprint(&req);
        assert_ne!(fp1, fp2);

        std::fs::write(&boot_jar, b"PK\x03\x04boot-v2").unwrap();
        let fp3 = worker.launch_fingerprint(&req);
        assert_ne!(fp2, fp3);

        std::fs::write(&nested_agent, b"PK\x03\x04nested-v2").unwrap();
        let fp4 = worker.launch_fingerprint(&req);
        assert_ne!(fp3, fp4);

        // Missing referenced agent in inherited JAVA_TOOL_OPTIONS marks launch_fingerprint uncacheable.
        std::fs::remove_file(&tool_agent).unwrap();
        let fp_missing = worker.launch_fingerprint(&req);
        assert!(rewind_core::hash::is_uncacheable_inputs_hash(&fp_missing));

        // When scrub_env is enabled, inherited JAVA_TOOL_OPTIONS/_JAVA_OPTIONS/JDK_JAVA_OPTIONS are stripped.
        let mut scrub_req = sample_req();
        scrub_req.perturbations.scrub_env = true;
        let fp_scrub = worker.launch_fingerprint(&scrub_req);
        assert!(!rewind_core::hash::is_uncacheable_inputs_hash(&fp_scrub));
    }

    #[test]
    fn v_rust_03_jvm_worker_tracks_module_path_and_upgrade_module_path_in_fingerprint() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvVarGuard::new(&["JAVA_TOOL_OPTIONS", "_JAVA_OPTIONS", "JDK_JAVA_OPTIONS"]);
        for k in ["JAVA_TOOL_OPTIONS", "_JAVA_OPTIONS", "JDK_JAVA_OPTIONS"] {
            env::remove_var(k);
        }

        let dir = crate::agent::tests::TestTempDir::new("worker-v-rust-03");
        let work_dir = dir.path().join("subproject");
        let agent_jar = dir.path().join("rewind-agent-all.jar");
        let mod_jar = work_dir.join("mods/app-mod.jar");
        let mod_dir_cls = work_dir.join("mod_classes/module-info.class");
        let p_mod_jar = work_dir.join("pmods/p-mod.jar");
        let upgrade_jar = work_dir.join("upgrade/u-mod.jar");
        let env_mod_jar = work_dir.join("env_mods/tool-mod.jar");
        let argfile_mod_jar = work_dir.join("arg_mods/arg-mod.jar");
        for p in [
            &mod_jar,
            &mod_dir_cls,
            &p_mod_jar,
            &upgrade_jar,
            &env_mod_jar,
            &argfile_mod_jar,
        ] {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        }
        std::fs::write(&agent_jar, b"PK\x03\x04rewind").unwrap();
        std::fs::write(&mod_jar, b"PK\x03\x04mod-v1").unwrap();
        std::fs::write(&mod_dir_cls, b"CLS-v1").unwrap();
        std::fs::write(&p_mod_jar, b"PK\x03\x04pmod-v1").unwrap();
        std::fs::write(&upgrade_jar, b"PK\x03\x04up-v1").unwrap();
        std::fs::write(&env_mod_jar, b"PK\x03\x04envmod-v1").unwrap();
        std::fs::write(&argfile_mod_jar, b"PK\x03\x04argmod-v1").unwrap();

        let argfile = work_dir.join("mod.args");
        std::fs::write(&argfile, "--module-path arg_mods/arg-mod.jar\n").unwrap();

        let mp_pair = env::join_paths(["mods/app-mod.jar", "mod_classes"])
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let mp_flag = format!("--module-path={mp_pair}");
        let mut worker = sample_worker(vec![
            mp_flag.as_str(),
            "-p",
            "pmods/p-mod.jar",
            "--upgrade-module-path",
            "upgrade/u-mod.jar",
            "@mod.args",
        ]);
        worker.agent_jar = agent_jar;
        worker.work_dir = work_dir.clone();

        env::set_var("JAVA_TOOL_OPTIONS", "--module-path=env_mods/tool-mod.jar");

        let req = sample_req();
        let cmd = worker
            .build_command(&req, dir.path(), &dir.path().join(".worker_config.json"))
            .unwrap();
        assert!(cmd.args.windows(2).any(|w| {
            w[0] == "-p" && w[1] == p_mod_jar.to_string_lossy()
        }));
        assert!(cmd.args.windows(2).any(|w| {
            w[0] == "--upgrade-module-path" && w[1] == upgrade_jar.to_string_lossy()
        }));

        let fp1 = worker.launch_fingerprint(&req);
        assert!(!rewind_core::hash::is_uncacheable_inputs_hash(&fp1));

        std::fs::write(&mod_jar, b"PK\x03\x04mod-v2").unwrap();
        let fp2 = worker.launch_fingerprint(&req);
        assert_ne!(fp1, fp2);

        std::fs::write(&mod_dir_cls, b"CLS-v2").unwrap();
        let fp3 = worker.launch_fingerprint(&req);
        assert_ne!(fp2, fp3);

        std::fs::write(&p_mod_jar, b"PK\x03\x04pmod-v2").unwrap();
        let fp4 = worker.launch_fingerprint(&req);
        assert_ne!(fp3, fp4);

        std::fs::write(&upgrade_jar, b"PK\x03\x04up-v2").unwrap();
        let fp5 = worker.launch_fingerprint(&req);
        assert_ne!(fp4, fp5);

        std::fs::write(&argfile_mod_jar, b"PK\x03\x04argmod-v2").unwrap();
        let fp6 = worker.launch_fingerprint(&req);
        assert_ne!(fp5, fp6);

        std::fs::write(&env_mod_jar, b"PK\x03\x04envmod-v2").unwrap();
        let fp7 = worker.launch_fingerprint(&req);
        assert_ne!(fp6, fp7);

        // Missing module-path target marks launch_fingerprint uncacheable.
        std::fs::remove_file(&p_mod_jar).unwrap();
        let fp_missing = worker.launch_fingerprint(&req);
        assert!(rewind_core::hash::is_uncacheable_inputs_hash(&fp_missing));
    }

    #[test]
    fn w_rust_01_jvm_worker_tracks_patch_module_in_fingerprint() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvVarGuard::new(&["JAVA_TOOL_OPTIONS", "_JAVA_OPTIONS", "JDK_JAVA_OPTIONS"]);
        for k in ["JAVA_TOOL_OPTIONS", "_JAVA_OPTIONS", "JDK_JAVA_OPTIONS"] {
            env::remove_var(k);
        }

        let dir = crate::agent::tests::TestTempDir::new("worker-w-rust-01");
        let work_dir = dir.path().join("subproject");
        let agent_jar = dir.path().join("rewind-agent-all.jar");
        let p_jar1 = work_dir.join("patches/base.jar");
        let p_dir_cls = work_dir.join("patches/dir/java/lang/H.class");
        let p_jar2 = work_dir.join("patches/sql.jar");
        let p_arg_jar = work_dir.join("patches/arg.jar");
        let p_env_jar = work_dir.join("patches/env.jar");
        for p in [&p_jar1, &p_dir_cls, &p_jar2, &p_arg_jar, &p_env_jar] {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        }
        std::fs::write(&agent_jar, b"PK\x03\x04rewind").unwrap();
        std::fs::write(&p_jar1, b"PK\x03\x04p1-v1").unwrap();
        std::fs::write(&p_dir_cls, b"H-v1").unwrap();
        std::fs::write(&p_jar2, b"PK\x03\x04p2-v1").unwrap();
        std::fs::write(&p_arg_jar, b"PK\x03\x04arg-v1").unwrap();
        std::fs::write(&p_env_jar, b"PK\x03\x04env-v1").unwrap();

        let argfile = work_dir.join("patch.args");
        std::fs::write(&argfile, "--patch-module java.xml=patches/arg.jar\n").unwrap();

        let pair = env::join_paths(["patches/base.jar", "patches/dir"])
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let inline_flag = format!("--patch-module=java.base={pair}");
        let mut worker = sample_worker(vec![
            inline_flag.as_str(),
            "--patch-module",
            "java.sql=patches/sql.jar",
            "@patch.args",
        ]);
        worker.agent_jar = agent_jar;
        worker.work_dir = work_dir.clone();

        env::set_var("JAVA_TOOL_OPTIONS", "--patch-module=java.logging=patches/env.jar");

        let req = sample_req();
        let cmd = worker
            .build_command(&req, dir.path(), &dir.path().join(".worker_config.json"))
            .unwrap();
        assert!(cmd.args.windows(2).any(|w| {
            w[0] == "--patch-module" && w[1] == format!("java.sql={}", p_jar2.display())
        }));

        let fp1 = worker.launch_fingerprint(&req);
        assert!(!rewind_core::hash::is_uncacheable_inputs_hash(&fp1));

        std::fs::write(&p_jar1, b"PK\x03\x04p1-v2").unwrap();
        let fp2 = worker.launch_fingerprint(&req);
        assert_ne!(fp1, fp2);

        std::fs::write(&p_dir_cls, b"H-v2").unwrap();
        let fp3 = worker.launch_fingerprint(&req);
        assert_ne!(fp2, fp3);

        std::fs::write(&p_jar2, b"PK\x03\x04p2-v2").unwrap();
        let fp4 = worker.launch_fingerprint(&req);
        assert_ne!(fp3, fp4);

        std::fs::write(&p_arg_jar, b"PK\x03\x04arg-v2").unwrap();
        let fp5 = worker.launch_fingerprint(&req);
        assert_ne!(fp4, fp5);

        std::fs::write(&p_env_jar, b"PK\x03\x04env-v2").unwrap();
        let fp6 = worker.launch_fingerprint(&req);
        assert_ne!(fp5, fp6);

        std::fs::remove_file(&p_jar2).unwrap();
        assert!(rewind_core::hash::is_uncacheable_inputs_hash(
            &worker.launch_fingerprint(&req)
        ));
    }

    #[test]
    fn w_rust_02_jvm_worker_tracks_javaagent_manifest_classpath_in_fingerprint() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvVarGuard::new(&["JAVA_TOOL_OPTIONS", "_JAVA_OPTIONS", "JDK_JAVA_OPTIONS"]);
        for k in ["JAVA_TOOL_OPTIONS", "_JAVA_OPTIONS", "JDK_JAVA_OPTIONS"] {
            env::remove_var(k);
        }

        let dir = crate::agent::tests::TestTempDir::new("worker-w-rust-02");
        let work_dir = dir.path().join("subproject");
        let libs_dir = work_dir.join("agents/libs");
        std::fs::create_dir_all(&libs_dir).unwrap();

        let agent_jar = dir.path().join("rewind-agent-all.jar");
        let top_agent = work_dir.join("agents/top.jar");
        let top_dep = libs_dir.join("top-dep.jar");
        let arg_agent = work_dir.join("agents/arg.jar");
        let arg_dep = libs_dir.join("arg-dep.jar");
        let env_agent = work_dir.join("agents/env.jar");
        let env_dep = libs_dir.join("env-dep.jar");

        std::fs::write(&agent_jar, b"PK\x03\x04rewind").unwrap();
        std::fs::write(&top_dep, build_stored_jar(&[("T.class", b"t-v1")])).unwrap();
        std::fs::write(
            &top_agent,
            build_stored_jar(&[(
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nClass-Path: libs/top-dep.jar\r\n",
            )]),
        )
        .unwrap();
        std::fs::write(&arg_dep, build_stored_jar(&[("A.class", b"a-v1")])).unwrap();
        std::fs::write(
            &arg_agent,
            build_stored_jar(&[(
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nClass-Path: libs/arg-dep.jar\r\n",
            )]),
        )
        .unwrap();
        std::fs::write(&env_dep, build_stored_jar(&[("E.class", b"e-v1")])).unwrap();
        std::fs::write(
            &env_agent,
            build_stored_jar(&[(
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nClass-Path: libs/env-dep.jar\r\n",
            )]),
        )
        .unwrap();

        let argfile = work_dir.join("agents.args");
        std::fs::write(&argfile, "-javaagent:agents/arg.jar\n").unwrap();

        let mut worker = sample_worker(vec!["-javaagent:agents/top.jar=k=v", "@agents.args"]);
        worker.agent_jar = agent_jar;
        worker.work_dir = work_dir;

        env::set_var("JAVA_TOOL_OPTIONS", "-javaagent:agents/env.jar=dbg");
        let req = sample_req();

        let fp1 = worker.launch_fingerprint(&req);
        assert!(!rewind_core::hash::is_uncacheable_inputs_hash(&fp1));

        std::fs::write(&top_dep, build_stored_jar(&[("T.class", b"t-v2")])).unwrap();
        let fp2 = worker.launch_fingerprint(&req);
        assert_ne!(fp1, fp2);

        std::fs::write(&arg_dep, build_stored_jar(&[("A.class", b"a-v2")])).unwrap();
        let fp3 = worker.launch_fingerprint(&req);
        assert_ne!(fp2, fp3);

        std::fs::write(&env_dep, build_stored_jar(&[("E.class", b"e-v2")])).unwrap();
        let fp4 = worker.launch_fingerprint(&req);
        assert_ne!(fp3, fp4);
    }

    #[test]
    fn af_rust_05_auto_injected_byte_buddy_records_provenance_marker_while_user_agent_does_not() {
        let jar_dir = crate::agent::tests::TestTempDir::new("af-rust-05-bb-provenance");
        let bb_jar = jar_dir.path().join("byte-buddy-agent-1.14.17.jar");
        let jar_bytes = build_stored_jar(&[(
            "META-INF/MANIFEST.MF",
            b"Manifest-Version: 1.0\r\nPremain-Class: net.bytebuddy.agent.Installer\r\n",
        )]);
        std::fs::write(&bb_jar, jar_bytes).unwrap();
        let cp = env::join_paths([
            Path::new("/tmp/classes"),
            bb_jar.as_path(),
            Path::new("/opt/rewind-agent-all.jar"),
        ])
        .unwrap()
        .to_string_lossy()
        .into_owned();

        let mut req21 = sample_req();
        req21.runtime_version = "21.0.5".to_string();

        // Auto-injected Byte Buddy emits `-Drewind.autoByteBuddyAgent=true` provenance marker.
        let mut auto_worker = sample_worker(vec!["-Xmx256m"]);
        auto_worker.classpath = cp.clone();
        let auto_cmd = auto_worker
            .build_command(&req21, Path::new("/tmp/run"), Path::new("/tmp/run/.worker_config.json"))
            .unwrap();
        assert_eq!(auto_cmd.args[0], "-javaagent:/opt/rewind-agent-all.jar");
        assert!(auto_cmd.args[1].contains("byte-buddy-agent"));
        assert_eq!(auto_cmd.args[2], "-Drewind.autoByteBuddyAgent=true");

        // Explicit user Byte Buddy agent in jvm_args does NOT emit auto provenance marker.
        let mut user_worker = sample_worker(vec![
            "-Drewind.classpathOrigin=cp",
            "-javaagent:/custom/byte-buddy-agent-1.14.17.jar=opt=1",
        ]);
        user_worker.classpath = cp;
        let user_cmd = user_worker
            .build_command(&req21, Path::new("/tmp/run"), Path::new("/tmp/run/.worker_config.json"))
            .unwrap();
        assert!(!user_cmd
            .args
            .iter()
            .any(|a| a == "-Drewind.autoByteBuddyAgent=true"));
        assert!(user_cmd
            .args
            .contains(&"-javaagent:/custom/byte-buddy-agent-1.14.17.jar=opt=1".to_string()));
    }
}
