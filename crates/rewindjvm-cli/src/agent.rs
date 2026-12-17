use anyhow::{bail, Context, Result};
use rewind_core::gradle::{
    extract_forwarded_gradle_properties, gradle_target_class, probe_gradle_tasks_with,
    resolve_gradle_test_task, select_gradle_task_probe, GradleProbeEnv, GradleTaskProbeMetadata,
};
use rewind_core::hash::sha256_hex;
use rewind_core::jdk_toolchain::{
    default_toolchains_root, resolve_java_executable_from_cache, validate_jdk_version, JdkArch,
    JdkOs, JdkVendor,
};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

include!(concat!(env!("OUT_DIR"), "/embedded_agent_jar.rs"));

#[derive(Clone, Debug)]
pub struct DiscoveredJvmEnv {
    pub java_exe: PathBuf,
    pub java_version: String,
    pub agent_jar: PathBuf,
    pub classpath_entries: Vec<PathBuf>,
    pub classpath_string: String,
    pub work_dir: PathBuf,
    pub jvm_args: Vec<String>,
    pub environment: Vec<(String, String)>,
}

pub fn find_java_executable() -> Result<PathBuf> {
    if let Ok(java_home) = env::var("JAVA_HOME") {
        let trimmed = java_home.trim();
        if !trimmed.is_empty() {
            let candidate = PathBuf::from(trimmed).join("bin").join("java");
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            let cand = dir.join("java");
            if cand.is_file() {
                return Ok(resolve_macos_java_stub(
                    cand,
                    cfg!(target_os = "macos"),
                    query_macos_java_home,
                ));
            }
        }
    }
    bail!("could not locate 'java' executable (checked JAVA_HOME/bin/java and PATH)")
}

/// Apple's `/usr/bin/java` is a launcher stub that re-resolves the JDK on every exec
/// (~20 ms per JVM launch) and has no `release` file beside it (forcing a `java -version`
/// spawn in `query_java_version`). When the PATH hit is that stub, ask `java_home` once for
/// the default JDK (the same selection the stub makes, honoring `JAVA_VERSION`) and use its
/// `bin/java`; on any failure keep the stub.
fn resolve_macos_java_stub(
    candidate: PathBuf,
    is_macos: bool,
    java_home: impl FnOnce() -> Option<String>,
) -> PathBuf {
    if !is_macos || candidate != Path::new("/usr/bin/java") {
        return candidate;
    }
    match java_home() {
        Some(home) if !home.trim().is_empty() => {
            let real = PathBuf::from(home.trim()).join("bin").join("java");
            if real.is_file() {
                real
            } else {
                candidate
            }
        }
        _ => candidate,
    }
}

fn query_macos_java_home() -> Option<String> {
    let out = Command::new("/usr/libexec/java_home").output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

pub fn query_java_version(java_exe: &Path) -> Result<String> {
    if let Some(home) = java_exe.parent().and_then(Path::parent) {
        if let Some(version) = rewind_core::capsule::release_version(home) {
            return Ok(version);
        }
    }
    let out = Command::new(java_exe)
        .arg("-version")
        .output()
        .with_context(|| format!("failed to invoke {} -version", java_exe.display()))?;
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    for line in combined.lines() {
        if let Some(start) = line.find('"') {
            if let Some(end) = line[start + 1..].find('"') {
                return Ok(line[start + 1..start + 1 + end].to_string());
            }
        }
    }
    Ok("17".to_string())
}

/// Locate the Rewind JVM agent JAR using the compiled-in embedded JAR bytes.
pub fn find_agent_jar(cli_agent_jar: Option<&Path>, start_dir: &Path) -> Result<PathBuf> {
    find_agent_jar_with_embedded(cli_agent_jar, start_dir, EMBEDDED_AGENT_JAR)
}

/// Locate the Rewind JVM agent JAR with explicit embedded JAR bytes.
///
/// Precedence:
/// 1. Explicit `--agent-jar` CLI path (must exist)
/// 2. `REWIND_AGENT_JAR` environment variable (must exist if non-empty)
/// 3. Non-empty `embedded_jar` bytes, extracted to `<rewind_home_or_tmp>/cache/agent/rewind-agent-all-<sha16>.jar`
/// 4. Only when `embedded_jar` is empty:
///    a) Rewind source repo root ancestors (`Cargo.toml` and `java/rewind-agent/build.gradle.kts`)
///    b) `$REWIND_HOME/lib/` (or `~/.rewind/lib/`)
///    c) `<exe_prefix>/lib/`
pub fn find_agent_jar_with_embedded(
    cli_agent_jar: Option<&Path>,
    start_dir: &Path,
    embedded_jar: &[u8],
) -> Result<PathBuf> {
    let current_exe = env::current_exe().ok();
    find_agent_jar_impl(
        cli_agent_jar,
        start_dir,
        current_exe.as_deref(),
        embedded_jar,
    )
}

fn find_agent_jar_impl(
    cli_agent_jar: Option<&Path>,
    start_dir: &Path,
    current_exe: Option<&Path>,
    embedded_jar: &[u8],
) -> Result<PathBuf> {
    if let Some(p) = cli_agent_jar {
        if p.is_file() {
            return Ok(fs_canon(p));
        }
        bail!("specified --agent-jar does not exist: {}", p.display());
    }

    if let Ok(env_jar) = env::var("REWIND_AGENT_JAR") {
        let trimmed = env_jar.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                return Ok(fs_canon(&p));
            }
            bail!("REWIND_AGENT_JAR does not exist: {}", p.display());
        }
    }

    // Use the embedded agent jar whenever present so standalone binaries always run
    // with their exact matching bundled agent rather than stale local/ancestor jars.
    if !embedded_jar.is_empty() {
        let cache_dir = rewind_home_dir()
            .unwrap_or_else(|| env::temp_dir().join("rewind"))
            .join("cache")
            .join("agent");
        return extract_embedded_agent_jar(embedded_jar, &cache_dir);
    }

    let mut roots = vec![start_dir.to_path_buf()];
    if let Some(exe_parent) = current_exe.and_then(|exe| exe.parent()) {
        roots.push(exe_parent.to_path_buf());
    }

    let repo_jar_rels = [
        "java/rewind-agent/build/libs/rewind-agent-all.jar",
        "java/rewind-agent/build/libs/rewind-agent.jar",
    ];

    for root in roots {
        let mut cur = Some(root.as_path());
        while let Some(dir) = cur {
            if is_rewind_repo_root(dir) {
                for rel in repo_jar_rels {
                    let cand = dir.join(rel);
                    if cand.is_file() {
                        return Ok(fs_canon(&cand));
                    }
                }
            }
            cur = dir.parent();
        }
    }

    // Check standard install.sh home location ($REWIND_HOME/lib or ~/.rewind/lib)
    if let Some(home) = rewind_home_dir() {
        for name in ["rewind-agent-all.jar", "rewind-agent.jar"] {
            let cand = home.join("lib").join(name);
            if cand.is_file() {
                return Ok(fs_canon(&cand));
            }
        }
    }

    if let Some(prefix) = current_exe
        .and_then(|exe| exe.parent())
        .and_then(|p| p.parent())
    {
        for name in ["rewind-agent-all.jar", "rewind-agent.jar"] {
            let cand = prefix.join("lib").join(name);
            if cand.is_file() {
                return Ok(fs_canon(&cand));
            }
        }
    }

    bail!(
        "could not locate rewind-agent.jar (checked --agent-jar, REWIND_AGENT_JAR, embedded agent jar, Rewind repo java/rewind-agent/build/libs/, $REWIND_HOME/lib/ or ~/.rewind/lib/, and <exe_prefix>/lib/)"
    )
}

fn is_rewind_repo_root(dir: &Path) -> bool {
    dir.join("Cargo.toml").is_file() && dir.join("java/rewind-agent/build.gradle.kts").is_file()
}

fn rewind_home_dir() -> Option<PathBuf> {
    env::var("REWIND_HOME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var("HOME")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .map(|h| PathBuf::from(h).join(".rewind"))
        })
}

static NEXT_AGENT_EXTRACT_ID: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

fn cached_agent_jar_matches(target: &Path, expected_len: usize, expected_sha256: &str) -> bool {
    let Ok(meta) = fs::metadata(target) else {
        return false;
    };
    if !meta.is_file() || meta.len() != expected_len as u64 {
        return false;
    }
    fs::read(target)
        .map(|existing| sha256_hex(&existing) == expected_sha256)
        .unwrap_or(false)
}

/// Extract embedded agent JAR bytes into a content-addressed cache file (`rewind-agent-all-<sha16>.jar`).
pub fn extract_embedded_agent_jar(bytes: &[u8], cache_dir: &Path) -> Result<PathBuf> {
    use std::io::Write;
    use std::sync::atomic::Ordering;

    if bytes.is_empty() {
        bail!("embedded rewind-agent-all.jar is empty");
    }
    let digest = sha256_hex(bytes);
    let sha16 = &digest[..digest.len().min(16)];
    let target = cache_dir.join(format!("rewind-agent-all-{sha16}.jar"));
    if cached_agent_jar_matches(&target, bytes.len(), &digest) {
        return Ok(fs_canon(&target));
    }
    fs::create_dir_all(cache_dir)
        .with_context(|| format!("failed to create agent cache dir {}", cache_dir.display()))?;

    let pid = std::process::id();
    let (mut tmp_file, tmp) = loop {
        let seq = NEXT_AGENT_EXTRACT_ID.fetch_add(1, Ordering::Relaxed);
        let candidate = cache_dir.join(format!("rewind-agent-all-{sha16}.{pid}.{seq}.tmp"));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(f) => break (f, candidate),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(err).with_context(|| {
                    format!(
                        "failed to create temporary agent jar {}",
                        candidate.display()
                    )
                });
            }
        }
    };

    let write_res = (|| -> std::io::Result<()> {
        tmp_file.write_all(bytes)?;
        tmp_file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        drop(tmp_file);
        let _ = fs::remove_file(&tmp);
        return Err(err).with_context(|| {
            format!("failed to write temporary agent jar {}", tmp.display())
        });
    }
    drop(tmp_file);

    if let Err(err) = fs::rename(&tmp, &target) {
        let _ = fs::remove_file(&tmp);
        if cached_agent_jar_matches(&target, bytes.len(), &digest) {
            return Ok(fs_canon(&target));
        }
        return Err(err).with_context(|| {
            format!(
                "failed to move temporary agent jar {} to {}",
                tmp.display(),
                target.display()
            )
        });
    }
    Ok(fs_canon(&target))
}

fn discover_custom_gradle_classes_dirs(classes_lang_dir: &Path) -> Vec<PathBuf> {
    let Ok(read_dir) = fs::read_dir(classes_lang_dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<(String, PathBuf)> = read_dir
        .filter_map(|res| res.ok())
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_dir() {
                return None;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == "test" || name == "main" {
                return None;
            }
            Some((name, path))
        })
        .collect();
    dirs.sort_by(|a, b| a.0.cmp(&b.0));
    dirs.into_iter().map(|(_, p)| p).collect()
}

fn push_unique_existing(entries: &mut Vec<PathBuf>, candidate: PathBuf) {
    if candidate.exists() && !entries.contains(&candidate) {
        entries.push(candidate);
    }
}

fn is_java_classpath_wildcard(entry: &Path) -> bool {
    entry == Path::new("*") || entry.file_name() == Some(std::ffi::OsStr::new("*"))
}

/// Expand Java classpath wildcard entries (`*` or `dir/*`) into sorted `.jar`/`.JAR` paths.
/// Preserves entries whose target directory cannot be read so downstream input hashing treats
/// them as unexpanded wildcards (cache-ineligible).
pub fn expand_java_classpath_wildcards(entries: &[PathBuf], base_dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        if !is_java_classpath_wildcard(entry) {
            out.push(entry.clone());
            continue;
        }
        let raw_dir = entry
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let dir = if raw_dir == Path::new(".") {
            base_dir.to_path_buf()
        } else if raw_dir.is_relative() {
            base_dir.join(raw_dir)
        } else {
            raw_dir.to_path_buf()
        };
        let Ok(rd) = fs::read_dir(&dir) else {
            out.push(entry.clone());
            continue;
        };
        let mut jars: Vec<(std::ffi::OsString, PathBuf)> = Vec::new();
        for sub in rd.flatten() {
            let p = sub.path();
            let is_jar = p
                .extension()
                .and_then(|s| s.to_str())
                .is_some_and(|ext| matches!(ext, "jar" | "JAR"));
            if is_jar && p.is_file() {
                jars.push((sub.file_name(), p));
            }
        }
        jars.sort_by(|a, b| a.0.cmp(&b.0));
        for (_, jar_path) in jars {
            out.push(jar_path);
        }
    }
    out
}

fn lexical_normalize_path(path: PathBuf) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    if out.as_os_str().is_empty() {
        path
    } else {
        out
    }
}

fn lexical_absolutize_against(base_dir: &Path, entry: &Path) -> PathBuf {
    if entry.is_absolute() {
        return entry.to_path_buf();
    }
    let abs_base = if base_dir.is_absolute() {
        base_dir.to_path_buf()
    } else if let Ok(cwd) = env::current_dir() {
        cwd.join(base_dir)
    } else {
        base_dir.to_path_buf()
    };
    lexical_normalize_path(abs_base.join(entry))
}

/// Expand Java classpath wildcards AND resolve any relative classpath entries (including
/// non-wildcard entries and unexpanded wildcard directories) to absolute paths against `base_dir`
/// so downstream hashing and worker launch resolve them against the same working directory.
pub(crate) fn resolve_classpath_entries_against_base(
    entries: &[PathBuf],
    base_dir: &Path,
) -> Vec<PathBuf> {
    let expanded = expand_java_classpath_wildcards(entries, base_dir);
    let mut out = Vec::with_capacity(expanded.len());
    for entry in expanded {
        if is_java_classpath_wildcard(&entry) {
            let raw_dir = entry
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            if raw_dir.is_relative() {
                out.push(lexical_absolutize_against(base_dir, raw_dir).join("*"));
            } else {
                out.push(entry);
            }
        } else if entry.is_relative() {
            out.push(lexical_absolutize_against(base_dir, &entry));
        } else {
            out.push(entry);
        }
    }
    out
}

/// Resolve a relative `@argfile` JVM argument token against `base_dir` so downstream hashing
/// and worker launch read the exact same file regardless of CLI working directory.
pub(crate) fn resolve_jvm_argfile_token_against_base(arg: &str, base_dir: &Path) -> String {
    let Some(raw_path) = arg.strip_prefix('@').filter(|s| !s.is_empty()) else {
        return arg.to_string();
    };
    let path = Path::new(raw_path);
    if path.is_relative() {
        format!("@{}", lexical_absolutize_against(base_dir, path).display())
    } else {
        arg.to_string()
    }
}

fn resolve_jvm_path_list_against_base(raw_list: &str, base_dir: &Path) -> Option<String> {
    let entries: Vec<PathBuf> = env::split_paths(raw_list)
        .filter(|p| !p.as_os_str().is_empty())
        .collect();
    if entries.is_empty() || entries.iter().all(|p| !p.is_relative()) {
        return None;
    }
    let resolved: Vec<PathBuf> = entries
        .into_iter()
        .map(|p| {
            if p.is_relative() {
                lexical_absolutize_against(base_dir, &p)
            } else {
                p
            }
        })
        .collect();
    env::join_paths(&resolved)
        .ok()
        .map(|joined| joined.to_string_lossy().into_owned())
}

fn is_two_token_module_path_flag(arg: &str) -> bool {
    matches!(arg, "--module-path" | "-p" | "--upgrade-module-path")
}

fn resolve_patch_module_value_against_base(val: &str, base_dir: &Path) -> Option<String> {
    let (module, raw_list) = val.split_once('=')?;
    if module.trim().is_empty() {
        return None;
    }
    let resolved_list = resolve_jvm_path_list_against_base(raw_list, base_dir)?;
    Some(format!("{module}={resolved_list}"))
}

fn resolve_two_token_jvm_flag_value(flag: &str, val: &str, base_dir: &Path) -> Option<String> {
    if is_two_token_module_path_flag(flag) {
        resolve_jvm_path_list_against_base(val, base_dir)
    } else if flag == "--patch-module" {
        resolve_patch_module_value_against_base(val, base_dir)
    } else {
        None
    }
}

/// Resolve relative `@argfile`, `-XX:VMOptionsFile=<path>`, `-XX:Flags=<path>`,
/// `-javaagent:<jar>[=opts]`, `-agentpath:<lib>[=opts]`, `-Xbootclasspath[/a|/p]:<paths>`,
/// `--module-path=<paths>`, `--upgrade-module-path=<paths>`, `--patch-module=<module>=<paths>`,
/// and `-Drewind.classSummaryFile=<path>` JVM argument tokens against `base_dir` so downstream
/// hashing and worker launch inspect the exact same files regardless of CLI working directory.
pub(crate) fn resolve_jvm_input_token_against_base(arg: &str, base_dir: &Path) -> String {
    if arg.starts_with('@') {
        return resolve_jvm_argfile_token_against_base(arg, base_dir);
    }
    for prefix in ["-XX:VMOptionsFile=", "-XX:Flags="] {
        if let Some(raw_path) = arg.strip_prefix(prefix) {
            if !raw_path.trim().is_empty() {
                let opts_path = Path::new(raw_path);
                if opts_path.is_relative() {
                    return format!(
                        "{prefix}{}",
                        lexical_absolutize_against(base_dir, opts_path).display()
                    );
                }
            }
            return arg.to_string();
        }
    }
    for prefix in ["-javaagent:", "-agentpath:"] {
        if let Some(rest) = arg.strip_prefix(prefix) {
            let (path_str, opts_suffix) = match rest.split_once('=') {
                Some((path, opts)) => (path, Some(opts)),
                None => (rest, None),
            };
            if !path_str.is_empty() {
                let path = Path::new(path_str);
                if path.is_relative() {
                    let abs = lexical_absolutize_against(base_dir, path);
                    return match opts_suffix {
                        Some(opts) => format!("{prefix}{}={opts}", abs.display()),
                        None => format!("{prefix}{}", abs.display()),
                    };
                }
            }
            return arg.to_string();
        }
    }
    for prefix in [
        "-Xbootclasspath/a:",
        "-Xbootclasspath/p:",
        "-Xbootclasspath:",
        "--module-path=",
        "--upgrade-module-path=",
    ] {
        if let Some(rest) = arg.strip_prefix(prefix) {
            if let Some(joined) = resolve_jvm_path_list_against_base(rest, base_dir) {
                return format!("{prefix}{joined}");
            }
            return arg.to_string();
        }
    }
    if let Some(rest) = arg.strip_prefix("--patch-module=") {
        if let Some(resolved_val) = resolve_patch_module_value_against_base(rest, base_dir) {
            return format!("--patch-module={resolved_val}");
        }
        return arg.to_string();
    }
    if let Some(raw_path) = arg.strip_prefix("-Drewind.classSummaryFile=") {
        let trimmed = raw_path.trim();
        if !trimmed.is_empty() {
            let summary_path = Path::new(trimmed);
            if summary_path.is_relative() {
                return format!(
                    "-Drewind.classSummaryFile={}",
                    lexical_absolutize_against(base_dir, summary_path).display()
                );
            }
        }
    }
    arg.to_string()
}

/// Resolve a sequence of JVM argument tokens against `base_dir`, including two-token
/// module-path and patch-module flags (`--module-path <val>`, `-p <val>`,
/// `--upgrade-module-path <val>`, `--patch-module <module>=<val>`).
pub(crate) fn resolve_jvm_input_tokens_against_base(
    args: &[String],
    base_dir: &Path,
) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut idx = 0usize;
    while idx < args.len() {
        let arg = &args[idx];
        if (is_two_token_module_path_flag(arg) || arg == "--patch-module") && idx + 1 < args.len() {
            out.push(arg.clone());
            let val = &args[idx + 1];
            out.push(
                resolve_two_token_jvm_flag_value(arg, val, base_dir)
                    .unwrap_or_else(|| val.clone()),
            );
            idx += 2;
            continue;
        }
        out.push(resolve_jvm_input_token_against_base(arg, base_dir));
        idx += 1;
    }
    out
}

fn finalize_classpath_entries(entries: Vec<PathBuf>, agent_jar: &Path) -> (Vec<PathBuf>, String) {
    let agent_canon = fs_canon(agent_jar);
    let mut full_cp_entries = entries.clone();
    if !full_cp_entries.iter().any(|p| fs_canon(p) == agent_canon) {
        full_cp_entries.push(agent_canon.clone());
    }
    // `agent_jar` is already passed separately and hashed by `hash_jvm_inputs_with_config`;
    // excluding it from `hash_entries` keeps check and recorded-cp replay identical.
    let hash_entries: Vec<PathBuf> = entries
        .into_iter()
        .filter(|p| fs_canon(p) != agent_canon)
        .collect();

    let cp_str = env::join_paths(&full_cp_entries)
        .map(|os| os.to_string_lossy().into_owned())
        .unwrap_or_else(|_| {
            full_cp_entries
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(":")
        });

    (hash_entries, cp_str)
}

pub fn resolve_classpath(cli_cp: Option<&str>, agent_jar: &Path, work_dir: &Path) -> (Vec<PathBuf>, String) {
    resolve_classpath_for_target(cli_cp, agent_jar, work_dir, None)
}

fn resolve_classpath_for_target(
    cli_cp: Option<&str>,
    agent_jar: &Path,
    work_dir: &Path,
    target: Option<&str>,
) -> (Vec<PathBuf>, String) {
    let raw_cp = cli_cp
        .map(str::to_string)
        .or_else(|| env::var("CLASSPATH").ok().filter(|s| !s.trim().is_empty()));
    let abs_work_dir = lexical_absolutize_against(Path::new("."), work_dir);

    let mut entries: Vec<PathBuf> = Vec::new();
    if let Some(cp) = raw_cp {
        let raw_parts: Vec<PathBuf> = env::split_paths(&cp)
            .filter(|p| !p.as_os_str().is_empty())
            .collect();
        entries.extend(resolve_classpath_entries_against_base(
            &raw_parts,
            &abs_work_dir,
        ));
    } else {
        for rel in ["build/classes/java/test", "build/classes/kotlin/test"] {
            push_unique_existing(&mut entries, abs_work_dir.join(rel));
        }
        for custom_dir in
            discover_custom_gradle_classes_dirs(&abs_work_dir.join("build/classes/java"))
        {
            push_unique_existing(&mut entries, custom_dir);
        }
        for custom_dir in
            discover_custom_gradle_classes_dirs(&abs_work_dir.join("build/classes/kotlin"))
        {
            push_unique_existing(&mut entries, custom_dir);
        }
        for default_rel in ["build/classes/java/main", "build/classes/kotlin/main"] {
            push_unique_existing(&mut entries, abs_work_dir.join(default_rel));
        }
        if abs_work_dir.join("pom.xml").is_file() {
            let selected = select_maven_modules_for_target(&abs_work_dir, target)
                .ok()
                .filter(|dirs| !dirs.is_empty());
            if let Some(mod_dirs) = selected {
                for mod_dir in mod_dirs {
                    push_unique_existing(&mut entries, mod_dir.join("target/test-classes"));
                    push_unique_existing(&mut entries, mod_dir.join("target/classes"));
                }
            } else {
                push_unique_existing(&mut entries, abs_work_dir.join("target/test-classes"));
                push_unique_existing(&mut entries, abs_work_dir.join("target/classes"));
                for mod_dir in discover_maven_module_dirs(&abs_work_dir) {
                    push_unique_existing(&mut entries, mod_dir.join("target/test-classes"));
                    push_unique_existing(&mut entries, mod_dir.join("target/classes"));
                }
            }
        } else {
            push_unique_existing(&mut entries, abs_work_dir.join("target/test-classes"));
            push_unique_existing(&mut entries, abs_work_dir.join("target/classes"));
        }
        push_unique_existing(&mut entries, abs_work_dir.clone());
        if entries.is_empty() {
            entries.push(abs_work_dir);
        }
    }

    finalize_classpath_entries(entries, agent_jar)
}

fn discover_maven_module_dirs(root: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(rd) = fs::read_dir(dir) else {
            return;
        };
        for entry in rd.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with('.')
                || matches!(name_str.as_ref(), "target" | "build" | "node_modules")
            {
                continue;
            }
            let path = entry.path();
            if path.join("pom.xml").is_file() {
                out.push(path.clone());
            }
            walk(&path, out);
        }
    }

    let mut mods = Vec::new();
    walk(root, &mut mods);
    mods.sort_by(|a, b| a.to_string_lossy().cmp(&b.to_string_lossy()));
    mods
}

fn select_maven_modules_for_target(root: &Path, target: Option<&str>) -> Result<Vec<PathBuf>> {
    let mut candidates = Vec::new();
    if root.join("pom.xml").is_file() {
        candidates.push(root.to_path_buf());
    }
    for sub in discover_maven_module_dirs(root) {
        if !candidates.contains(&sub) {
            candidates.push(sub);
        }
    }
    let compiled_dirs: Vec<PathBuf> = candidates
        .iter()
        .filter(|dir| {
            dir.join("target/test-classes").is_dir() || dir.join("target/classes").is_dir()
        })
        .cloned()
        .collect();

    if let Some(class_name) = target.and_then(gradle_target_class) {
        let rel_path = class_name.replace('.', "/");
        let class_rel = format!("{rel_path}.class");
        let owning_compiled: Vec<PathBuf> = compiled_dirs
            .iter()
            .filter(|dir| {
                dir.join("target/test-classes").join(&class_rel).is_file()
                    || dir.join("target/classes").join(&class_rel).is_file()
            })
            .cloned()
            .collect();
        if !owning_compiled.is_empty() {
            return Ok(owning_compiled);
        }

        let source_candidates = [
            format!("src/test/java/{rel_path}.java"),
            format!("src/test/kotlin/{rel_path}.kt"),
            format!("src/main/java/{rel_path}.java"),
            format!("src/main/kotlin/{rel_path}.kt"),
        ];
        for cand in &candidates {
            if source_candidates.iter().any(|rel| cand.join(rel).is_file()) {
                bail!(
                    "target class '{}' found in source under {} but not compiled; run `mvn test-compile` first",
                    class_name,
                    cand.display()
                );
            }
        }
    }

    Ok(compiled_dirs)
}

fn maven_pom_chain_hash(root: &Path, module_dir: &Path) -> String {
    let canon_root = fs_canon(root);
    let canon_mod = fs_canon(module_dir);
    let mut files_to_hash: Vec<(String, PathBuf)> = Vec::new();
    let mut cur: Option<&Path> = Some(canon_mod.as_path());
    while let Some(dir) = cur {
        let pom = dir.join("pom.xml");
        if pom.is_file() {
            let label = dir
                .strip_prefix(&canon_root)
                .ok()
                .map(|rel| {
                    if rel.as_os_str().is_empty() {
                        "pom.xml".to_string()
                    } else {
                        format!("{}/pom.xml", rel.to_string_lossy())
                    }
                })
                .unwrap_or_else(|| pom.to_string_lossy().into_owned());
            files_to_hash.push((label, pom));
        }
        if dir == canon_root || !dir.starts_with(&canon_root) {
            break;
        }
        cur = dir.parent();
    }
    for mvn_cfg in [
        ".mvn/maven.config",
        ".mvn/jvm.config",
        ".mvn/extensions.xml",
    ] {
        let p = canon_root.join(mvn_cfg);
        if p.is_file() {
            files_to_hash.push((mvn_cfg.to_string(), p));
        }
    }
    files_to_hash.sort_by(|a, b| a.0.cmp(&b.0));

    let mut buf = Vec::new();
    for (name, path) in files_to_hash {
        buf.extend_from_slice(name.as_bytes());
        buf.push(0);
        if let Ok(bytes) = fs::read(&path) {
            buf.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
            buf.extend_from_slice(&bytes);
        }
        buf.push(0);
    }
    let digest = sha256_hex(&buf);
    digest[..digest.len().min(16)].to_string()
}

fn probe_maven_classpath(root: &Path, target: Option<&str>, no_cache: bool) -> Result<Vec<PathBuf>> {
    if env::var("REWIND_SKIP_MAVEN_PROBE").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    {
        return Ok(Vec::new());
    }
    let dirs_to_probe = select_maven_modules_for_target(root, target)?;
    if dirs_to_probe.is_empty() {
        return Ok(Vec::new());
    }
    let mvn_bin = env::var("REWIND_MVN_BIN")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| {
            if root.join("mvnw").is_file() {
                root.join("mvnw").to_string_lossy().into_owned()
            } else {
                "mvn".to_string()
            }
        });
    let mut entries = Vec::new();
    for dir in &dirs_to_probe {
        push_unique_existing(&mut entries, dir.join("target/test-classes"));
        push_unique_existing(&mut entries, dir.join("target/classes"));
    }
    for dir in &dirs_to_probe {
        let pom_hash = maven_pom_chain_hash(root, dir);
        let out_file = dir
            .join("target")
            .join(format!(".rewind-mvn-test-{pom_hash}.cp"));
        let cache_fresh = !no_cache && out_file.is_file();
        let module_rel = dir
            .strip_prefix(root)
            .ok()
            .filter(|rel| !rel.as_os_str().is_empty())
            .map(|rel| rel.to_string_lossy().into_owned());
        let module_label = module_rel
            .clone()
            .unwrap_or_else(|| dir.display().to_string());
        if !cache_fresh {
            let mut cmd = Command::new(&mvn_bin);
            cmd.current_dir(root);
            cmd.args(["-q", "-o"]);
            if let Some(ref rel) = module_rel {
                cmd.args(["-pl", rel]);
            }
            cmd.args([
                "-DincludeScope=test",
                &format!("-Dmdep.outputFile={}", out_file.display()),
                "dependency:build-classpath",
            ]);
            match cmd.output() {
                Ok(output) if output.status.success() => {}
                Ok(output) => {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    let stdout = String::from_utf8_lossy(&output.stdout);
                    let detail = stderr
                        .lines()
                        .chain(stdout.lines())
                        .map(str::trim)
                        .find(|line| !line.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("exit status {}", output.status));
                    bail!(
                        "Maven offline classpath probe (`mvn -o`) failed for {}: {}. Run `mvn test-compile dependency:go-offline` or pass `--cp`.",
                        module_label,
                        detail
                    );
                }
                Err(err) => {
                    bail!(
                        "Maven offline classpath probe (`mvn -o`) failed for {}: {}. Run `mvn test-compile dependency:go-offline` or pass `--cp`.",
                        module_label,
                        err
                    );
                }
            }
        }
        let raw = fs::read_to_string(&out_file).with_context(|| {
            format!(
                "failed to read Maven classpath output {}",
                out_file.display()
            )
        })?;
        let raw_parts: Vec<PathBuf> = env::split_paths(raw.trim())
            .filter(|p| !p.as_os_str().is_empty())
            .collect();
        for part in resolve_classpath_entries_against_base(&raw_parts, root) {
            push_unique_existing(&mut entries, part);
        }
    }
    Ok(entries)
}

/// Resolve the JVM classpath, prioritizing `gradle_task`'s subproject/source-set classes
/// directories when `cli_cp` and `CLASSPATH` are absent.
pub fn resolve_classpath_with_gradle_task(
    cli_cp: Option<&str>,
    agent_jar: &Path,
    work_dir: &Path,
    gradle_task: Option<&str>,
) -> (Vec<PathBuf>, String) {
    let ctx = ProbeContext::default();
    match resolve_launch(cli_cp, agent_jar, work_dir, gradle_task, &[], None, &ctx) {
        Ok((entries, cp, _)) => (entries, cp),
        Err(_) => heuristic_classpath(cli_cp, agent_jar, work_dir, gradle_task, None),
    }
}

/// How `resolve_launch` runs the Gradle classpath probe.
#[derive(Clone, Debug, Default)]
pub struct ProbeContext {
    /// The task came from the user's `--gradle-task`: a failed probe is an error instead of a
    /// heuristic fallback (a recorded task on replay is not required).
    pub task_required: bool,
    /// `JAVA_HOME` for the probe (the JDK chosen with `--jdk-vendor/--jdk-version`).
    pub java_home: Option<PathBuf>,
    /// Ignore the cached probe result (`rewind check --no-cache`).
    pub no_cache: bool,
    /// Extra Gradle CLI arguments forwarded to the Gradle classpath probe (`--gradle-arg`).
    pub gradle_args: Vec<String>,
}

/// Returns true if `arg` is a JVM option whose value is passed as the following token.
pub(crate) fn is_two_token_jvm_flag(arg: &str) -> bool {
    matches!(
        arg,
        "--add-opens"
            | "--add-exports"
            | "--add-reads"
            | "--add-modules"
            | "--patch-module"
            | "--limit-modules"
            | "--upgrade-module-path"
            | "--module-path"
            | "-p"
    )
}

/// `JAVA_HOME` for a `<home>/bin/java` executable.
pub(crate) fn java_home_of(java_exe: &Path) -> Option<PathBuf> {
    let bin = java_exe.parent()?;
    (bin.file_name()? == "bin").then(|| bin.parent().map(Path::to_path_buf))?
}

/// Resolve classpath and Gradle `Test` task metadata. `target` (a CLI test target such as
/// `pkg.Cls#method`) picks the task that owns the class when several projects match. Errors: a
/// target class whose source exists but is not compiled, and a failed probe for a required task
/// (`ctx.task_required`); other probe failures warn and fall back to heuristics. The worker args
/// record where the classpath came from as `-Drewind.classpathOrigin=` (`gradle-probe`,
/// `maven-probe`, `heuristic` or `cp`) and, only for a probed classpath, `-Drewind.gradleTask=`.
pub(crate) fn resolve_launch(
    cli_cp: Option<&str>,
    agent_jar: &Path,
    root: &Path,
    task: Option<&str>,
    args: &[String],
    target: Option<&str>,
    ctx: &ProbeContext,
) -> Result<(Vec<PathBuf>, String, GradleTaskProbeMetadata)> {
    let explicit_cp = cli_cp.is_some() || env::var("CLASSPATH").is_ok_and(|s| !s.trim().is_empty());
    let task = task.map(str::trim).filter(|t| !t.is_empty());
    let mut meta = GradleTaskProbeMetadata::default();
    let mut selected = None;
    let mut probed_origin = None;
    let is_gradle = ["gradlew", "gradlew.bat", "build.gradle", "build.gradle.kts"]
        .iter()
        .any(|f| root.join(f).is_file());
    if task.is_some() || (!explicit_cp && is_gradle) {
        let info = resolve_gradle_test_task(root, task);
        let mut probe_prop_args = Vec::with_capacity(args.len() + ctx.gradle_args.len());
        probe_prop_args.extend(args.iter().cloned());
        probe_prop_args.extend(ctx.gradle_args.iter().cloned());
        let props = extract_forwarded_gradle_properties(&probe_prop_args);
        let env = GradleProbeEnv {
            java_home: ctx.java_home.clone(),
            no_cache: ctx.no_cache,
        };
        match probe_gradle_tasks_with(root, &info, &props, &env) {
            Ok(probes) => {
                let class = target.and_then(gradle_target_class);
                let selection = select_gradle_task_probe(probes, root, class.as_deref())?;
                if let Some(warning) = &selection.warning {
                    eprintln!("warning: {warning}");
                }
                selected = Some(selection.probe.task_path.clone().unwrap_or(info.task_path));
                meta = selection.probe;
                probed_origin = Some("gradle-probe");
            }
            Err(err) if ctx.task_required => {
                bail!(
                    "--gradle-task {}: the Gradle classpath probe failed: {err:#}",
                    task.unwrap_or(&info.task_path)
                );
            }
            Err(err) => {
                let cause = format!("{err:#}");
                let cause = cause.lines().next().unwrap_or_default();
                eprintln!(
                    "warning: Gradle classpath probe failed ({cause}); using heuristic classpath from build/ directories"
                );
            }
        }
    } else if !explicit_cp && root.join("pom.xml").is_file() {
        match probe_maven_classpath(root, target, ctx.no_cache) {
            Ok(mvn_cp) if !mvn_cp.is_empty() => {
                meta.classpath = mvn_cp;
                probed_origin = Some("maven-probe");
            }
            Ok(_) => {}
            Err(err) => {
                let msg = format!("{err:#}");
                if msg.contains("not compiled; run `mvn test-compile`") {
                    return Err(err);
                }
                eprintln!("warning: {msg}; falling back to heuristic classpath");
            }
        }
    }
    let origin = match probed_origin {
        Some(probe) if cli_cp.is_none() && !meta.classpath.is_empty() => probe,
        _ if explicit_cp => "cp",
        _ => "heuristic",
    };
    let effective_work_dir = meta
        .working_dir
        .as_deref()
        .map(|wd| lexical_absolutize_against(root, wd))
        .unwrap_or_else(|| lexical_absolutize_against(Path::new("."), root));
    let (entries, cp) = if meta.classpath.is_empty() || cli_cp.is_some() {
        heuristic_classpath_with_effective_dir(
            cli_cp,
            agent_jar,
            root,
            &effective_work_dir,
            task,
            target,
        )
    } else {
        let mut entries =
            resolve_classpath_entries_against_base(&meta.classpath, &effective_work_dir);
        for dir in
            resolve_classpath_entries_against_base(&meta.test_classes_dirs, &effective_work_dir)
        {
            if !entries.contains(&dir) {
                entries.push(dir);
            }
        }
        finalize_classpath_entries(entries, agent_jar)
    };
    // Sanitize Gradle-probed JVM args for Rewind's classpath (`-cp`) worker launch:
    // 1. Strip foreign coverage agents (e.g. jacocoagent.jar) that break deterministic replay.
    // 2. Rewrite `--add-opens=<mod>/<pkg>=<named>` to `ALL-UNNAMED` since Rewind runs on `-cp`.
    let mut sanitized_jvm_args = Vec::with_capacity(meta.jvm_args.len());
    let mut idx = 0;
    while idx < meta.jvm_args.len() {
        let arg = &meta.jvm_args[idx];
        if arg.starts_with("-javaagent:") && arg.to_ascii_lowercase().contains("jacoco") {
            idx += 1;
            continue;
        }
        if let Some(rest) = arg.strip_prefix("--add-opens=") {
            if let Some((lhs, target_mod)) = rest.rsplit_once('=') {
                if target_mod != "ALL-UNNAMED" {
                    sanitized_jvm_args.push(format!("--add-opens={lhs}=ALL-UNNAMED"));
                    idx += 1;
                    continue;
                }
            }
        } else if arg == "--add-opens" && idx + 1 < meta.jvm_args.len() {
            let next_val = &meta.jvm_args[idx + 1];
            if let Some((lhs, target_mod)) = next_val.rsplit_once('=') {
                sanitized_jvm_args.push("--add-opens".to_string());
                if target_mod != "ALL-UNNAMED" {
                    sanitized_jvm_args.push(format!("{lhs}=ALL-UNNAMED"));
                } else {
                    sanitized_jvm_args.push(next_val.clone());
                }
                idx += 2;
                continue;
            }
        }
        if (is_two_token_module_path_flag(arg) || arg == "--patch-module")
            && idx + 1 < meta.jvm_args.len()
        {
            let val = &meta.jvm_args[idx + 1];
            sanitized_jvm_args.push(arg.clone());
            sanitized_jvm_args.push(
                resolve_two_token_jvm_flag_value(arg, val, &effective_work_dir)
                    .unwrap_or_else(|| val.clone()),
            );
            idx += 2;
            continue;
        }
        sanitized_jvm_args.push(resolve_jvm_input_token_against_base(
            arg,
            &effective_work_dir,
        ));
        idx += 1;
    }
    meta.jvm_args = sanitized_jvm_args;
    for (k, v) in &meta.system_properties {
        let prefix = format!("-D{k}=");
        if !meta.jvm_args.iter().any(|a| a.starts_with(&prefix)) {
            meta.jvm_args.push(resolve_jvm_input_token_against_base(
                &format!("{prefix}{v}"),
                &effective_work_dir,
            ));
        }
    }
    if let Some(task) = selected.filter(|_| origin == "gradle-probe") {
        meta.jvm_args.push(format!("-Drewind.gradleTask={task}"));
    }
    meta.jvm_args.push(format!("-Drewind.classpathOrigin={origin}"));
    let mut arg_idx = 0;
    while arg_idx < args.len() {
        let arg = &args[arg_idx];
        if is_two_token_jvm_flag(arg) && arg_idx + 1 < args.len() {
            let raw_val = &args[arg_idx + 1];
            let val = resolve_two_token_jvm_flag_value(arg, raw_val, &effective_work_dir)
                .unwrap_or_else(|| raw_val.clone());
            if !meta
                .jvm_args
                .windows(2)
                .any(|w| w[0] == *arg && w[1] == val)
            {
                meta.jvm_args.push(arg.clone());
                meta.jvm_args.push(val);
            }
            arg_idx += 2;
            continue;
        }
        if !arg.starts_with("-P") {
            let resolved = resolve_jvm_input_token_against_base(arg, &effective_work_dir);
            if !meta.jvm_args.contains(&resolved) {
                meta.jvm_args.push(resolved);
            }
        }
        arg_idx += 1;
    }
    Ok((entries, cp, meta))
}

fn heuristic_classpath(
    cli_cp: Option<&str>,
    agent_jar: &Path,
    work_dir: &Path,
    gradle_task: Option<&str>,
    target: Option<&str>,
) -> (Vec<PathBuf>, String) {
    heuristic_classpath_with_effective_dir(
        cli_cp,
        agent_jar,
        work_dir,
        work_dir,
        gradle_task,
        target,
    )
}

fn heuristic_classpath_with_effective_dir(
    cli_cp: Option<&str>,
    agent_jar: &Path,
    project_root: &Path,
    effective_work_dir: &Path,
    gradle_task: Option<&str>,
    target: Option<&str>,
) -> (Vec<PathBuf>, String) {
    let raw_cp = cli_cp
        .map(str::to_string)
        .or_else(|| env::var("CLASSPATH").ok().filter(|s| !s.trim().is_empty()));
    let trimmed_task = gradle_task.map(str::trim).filter(|s| !s.is_empty());
    if raw_cp.is_some() {
        return resolve_classpath_for_target(cli_cp, agent_jar, effective_work_dir, target);
    }
    if trimmed_task.is_none() {
        return resolve_classpath_for_target(None, agent_jar, project_root, target);
    }

    let abs_root = lexical_absolutize_against(Path::new("."), project_root);
    let task_info = rewind_core::gradle::resolve_gradle_test_task(&abs_root, trimmed_task);
    let mut entries: Vec<PathBuf> = Vec::new();
    for rel in &task_info.classes_dirs {
        push_unique_existing(&mut entries, abs_root.join(rel));
    }
    if let Some((proj_path, _)) = task_info.task_path.rsplit_once(':') {
        let rel_prefix = proj_path.trim_start_matches(':').replace(':', "/");
        if !rel_prefix.is_empty() {
            for rel in [
                format!("{rel_prefix}/build/classes/java/main"),
                format!("{rel_prefix}/build/classes/kotlin/main"),
                format!("{rel_prefix}/build/resources/main"),
            ] {
                push_unique_existing(&mut entries, abs_root.join(rel));
            }
        }
    }
    let (default_entries, _) = resolve_classpath_for_target(None, agent_jar, &abs_root, target);
    for p in default_entries {
        if !entries.contains(&p) {
            entries.push(p);
        }
    }

    finalize_classpath_entries(entries, agent_jar)
}

/// Resolve a cached `java` executable from `toolchains_root` matching optional `jdk_vendor` and `jdk_version`.
///
/// Returns an actionable error instructing the user to run `rewind setup jdk` when no matching
/// cached toolchain is installed.
pub fn resolve_cached_java_in_root(
    toolchains_root: &Path,
    jdk_vendor: Option<JdkVendor>,
    jdk_version: Option<u16>,
) -> Result<PathBuf> {
    if let Some(version) = jdk_version {
        validate_jdk_version(version)?;
    }

    let os = JdkOs::host_default();
    let arch = JdkArch::host_default();
    if let Some(toolchain) =
        resolve_java_executable_from_cache(toolchains_root, jdk_vendor, jdk_version, os, arch)?
    {
        return Ok(toolchain.java_exe);
    }

    let vendor_hint = jdk_vendor.unwrap_or(JdkVendor::Temurin);
    let version_hint = jdk_version.unwrap_or(21);
    bail!(
        "no cached JDK toolchain found in {} for vendor={} version={} ({}-{}); run `rewind setup jdk --vendor {} --version {}`",
        toolchains_root.display(),
        jdk_vendor.map_or("any", JdkVendor::as_str),
        jdk_version.map_or_else(|| "any".to_string(), |v| v.to_string()),
        os,
        arch,
        vendor_hint,
        version_hint,
    )
}

/// Resolve a cached `java` executable from [`default_toolchains_root`].
pub fn resolve_cached_java_executable(
    jdk_vendor: Option<JdkVendor>,
    jdk_version: Option<u16>,
) -> Result<PathBuf> {
    let root = default_toolchains_root();
    resolve_cached_java_in_root(&root, jdk_vendor, jdk_version)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn discover_launch(
    cli_cp: Option<&str>,
    cli_agent_jar: Option<&Path>,
    jdk_vendor: Option<JdkVendor>,
    jdk_version: Option<u16>,
    gradle_task: Option<&str>,
    args: &[String],
    target: Option<&str>,
    probe: ProbeContext,
) -> Result<DiscoveredJvmEnv> {
    let root = env::current_dir().context("failed to determine current working directory")?;
    discover_launch_at(
        &root,
        cli_cp,
        cli_agent_jar,
        jdk_vendor,
        jdk_version,
        gradle_task,
        args,
        target,
        probe,
    )
}

/// The launch resolution `rewind check` performs from the current directory (Gradle/Maven probe,
/// classpath heuristics, local JDK), rooted at `root` instead. `probe` carries the caller's probe
/// options (`no_cache`); the required-task flag and `JAVA_HOME` are filled in here.
#[allow(clippy::too_many_arguments)]
pub fn discover_launch_at(
    root: &Path,
    cli_cp: Option<&str>,
    cli_agent_jar: Option<&Path>,
    jdk_vendor: Option<JdkVendor>,
    jdk_version: Option<u16>,
    gradle_task: Option<&str>,
    args: &[String],
    target: Option<&str>,
    probe: ProbeContext,
) -> Result<DiscoveredJvmEnv> {
    let root = root.to_path_buf();
    let agent_jar = find_agent_jar(cli_agent_jar, &root)?;
    // Resolve a requested JDK first so the Gradle probe runs under it too.
    let requested_java = if jdk_vendor.is_some() || jdk_version.is_some() {
        Some(resolve_cached_java_executable(jdk_vendor, jdk_version)?)
    } else {
        None
    };
    let ctx = ProbeContext {
        task_required: gradle_task.is_some_and(|t| !t.trim().is_empty()),
        java_home: requested_java.as_deref().and_then(java_home_of),
        ..probe
    };
    let (classpath_entries, classpath_string, meta) =
        resolve_launch(cli_cp, &agent_jar, &root, gradle_task, args, target, &ctx)?;
    let java_exe = match requested_java {
        Some(java) => java,
        None => meta
            .java_executable
            .filter(|p| p.is_file())
            .map(Ok)
            .unwrap_or_else(find_java_executable)?,
    };
    let java_version = query_java_version(&java_exe)?;
    let work_dir = meta
        .working_dir
        .as_deref()
        .map(|wd| lexical_absolutize_against(&root, wd))
        .unwrap_or(root);
    Ok(DiscoveredJvmEnv {
        java_exe,
        java_version,
        agent_jar,
        classpath_entries,
        classpath_string,
        work_dir,
        jvm_args: meta.jvm_args,
        environment: meta.environment.into_iter().collect(),
    })
}

pub fn discover_jvm_env(
    cli_cp: Option<&str>,
    cli_agent_jar: Option<&Path>,
) -> Result<DiscoveredJvmEnv> {
    discover_launch(
        cli_cp,
        cli_agent_jar,
        None,
        None,
        None,
        &[],
        None,
        ProbeContext::default(),
    )
}

/// Discover the JVM environment, optionally selecting a cached hermetic JDK toolchain.
///
/// When both `jdk_vendor` and `jdk_version` are `None`, delegates directly to
/// [`discover_jvm_env`] with unchanged default behavior.
pub fn discover_jvm_env_with_toolchain(
    cli_cp: Option<&str>,
    cli_agent_jar: Option<&Path>,
    jdk_vendor: Option<JdkVendor>,
    jdk_version: Option<u16>,
) -> Result<DiscoveredJvmEnv> {
    discover_jvm_env_with_toolchain_and_gradle_task(
        cli_cp,
        cli_agent_jar,
        jdk_vendor,
        jdk_version,
        None,
    )
}

/// Discover the JVM environment with optional cached hermetic JDK toolchain and `--gradle-task`.
pub fn discover_jvm_env_with_toolchain_and_gradle_task(
    cli_cp: Option<&str>,
    cli_agent_jar: Option<&Path>,
    jdk_vendor: Option<JdkVendor>,
    jdk_version: Option<u16>,
    gradle_task: Option<&str>,
) -> Result<DiscoveredJvmEnv> {
    discover_launch(
        cli_cp,
        cli_agent_jar,
        jdk_vendor,
        jdk_version,
        gradle_task,
        &[],
        None,
        ProbeContext::default(),
    )
}

fn fs_canon(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, MutexGuard};

    pub(crate) static ENV_LOCK: Mutex<()> = Mutex::new(());
    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    pub(crate) struct EnvVarGuard {
        _lock: MutexGuard<'static, ()>,
        saved: Vec<(&'static str, Option<OsString>)>,
    }

    impl EnvVarGuard {
        pub(crate) fn acquire(vars: &[&'static str]) -> Self {
            let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let saved = vars.iter().map(|&k| (k, env::var_os(k))).collect();
            Self { _lock: lock, saved }
        }

        pub(crate) fn set(&self, key: &str, value: &Path) {
            env::set_var(key, value);
        }

        pub(crate) fn remove(&self, key: &str) {
            env::remove_var(key);
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            for (key, prev) in &self.saved {
                match prev {
                    Some(v) => env::set_var(key, v),
                    None => env::remove_var(key),
                }
            }
        }
    }

    pub(crate) struct TestTempDir(PathBuf);

    impl TestTempDir {
        pub(crate) fn new(label: &str) -> Self {
            let seq = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = env::temp_dir().join(format!(
                "rewind-agent-test-{label}-{}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        pub(crate) fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    pub(crate) fn write_fake_file(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, bytes).unwrap();
    }

    fn sha16_for(bytes: &[u8]) -> String {
        let digest = sha256_hex(bytes);
        digest[..digest.len().min(16)].to_string()
    }

    #[test]
    fn resolve_macos_java_stub_uses_java_home_only_for_the_stub() {
        let root = TestTempDir::new("macos-java-stub");
        let jdk = root.path().join("jdk");
        let real = jdk.join("bin").join("java");
        write_fake_file(&real, b"java");
        let stub = PathBuf::from("/usr/bin/java");
        let home_ok = || Some(format!("{}\n", jdk.display()));

        // Stub + java_home ok -> real JDK binary.
        assert_eq!(resolve_macos_java_stub(stub.clone(), true, home_ok), real);
        // Stub + java_home failure / empty output / nonexistent dir -> stub unchanged.
        assert_eq!(resolve_macos_java_stub(stub.clone(), true, || None), stub);
        assert_eq!(
            resolve_macos_java_stub(stub.clone(), true, || Some(" \n".to_string())),
            stub
        );
        let missing = root.path().join("missing").display().to_string();
        assert_eq!(
            resolve_macos_java_stub(stub.clone(), true, move || Some(missing)),
            stub
        );
        // Not macOS -> stub path untouched, java_home never asked.
        assert_eq!(
            resolve_macos_java_stub(stub.clone(), false, || panic!("java_home invoked")),
            stub
        );
        // Non-stub candidate -> unchanged, java_home never asked.
        assert_eq!(
            resolve_macos_java_stub(real.clone(), true, || panic!("java_home invoked")),
            real
        );
    }

    #[test]
    fn find_java_executable_prefers_java_home_unchanged() {
        let env_guard = EnvVarGuard::acquire(&["JAVA_HOME"]);
        let root = TestTempDir::new("find-java-home");
        let java = root.path().join("bin").join("java");
        write_fake_file(&java, b"java");
        env_guard.set("JAVA_HOME", root.path());
        assert_eq!(find_java_executable().unwrap(), java);
    }

    #[test]
    fn extract_embedded_agent_jar_writes_content_addressed_cache_file() {
        let root = TestTempDir::new("extract");
        let cache_dir = root.path().join("cache");
        let payload = b"PK\x03\x04fake-agent-jar-bytes";

        let extracted = extract_embedded_agent_jar(payload, &cache_dir).unwrap();
        let expected_name = format!("rewind-agent-all-{}.jar", sha16_for(payload));
        assert_eq!(
            extracted.file_name().and_then(|n| n.to_str()),
            Some(expected_name.as_str())
        );
        assert_eq!(fs::read(&extracted).unwrap(), payload);

        // Second call reuses the cached file cleanly.
        let extracted_again = extract_embedded_agent_jar(payload, &cache_dir).unwrap();
        assert_eq!(extracted, extracted_again);
    }

    #[test]
    fn extract_embedded_agent_jar_rejects_empty_bytes() {
        let root = TestTempDir::new("empty");
        assert!(extract_embedded_agent_jar(&[], root.path()).is_err());
    }

    #[test]
    fn find_agent_jar_never_picks_up_stale_jar_in_ancestor_dir() {
        let env_guard = EnvVarGuard::acquire(&["REWIND_HOME", "REWIND_AGENT_JAR"]);
        let root = TestTempDir::new("stale-ancestor");

        let rewind_home = root.path().join("rewind_home");
        fs::create_dir_all(&rewind_home).unwrap();
        env_guard.set("REWIND_HOME", &rewind_home);
        env_guard.remove("REWIND_AGENT_JAR");

        let stale_parent = root.path().join("stale_parent");
        let work = stale_parent.join("child").join("work");
        fs::create_dir_all(&work).unwrap();
        let stale_jar = stale_parent.join("rewind-agent-all.jar");
        write_fake_file(&stale_jar, b"stale-ancestor-jar");
        write_fake_file(&stale_parent.join("rewind-agent.jar"), b"stale-ancestor-jar-2");

        // Non-empty embedded jar extracts into <REWIND_HOME>/cache/agent/rewind-agent-all-<sha16>.jar
        // and never picks up <root>/stale_parent/rewind-agent-all.jar.
        let embedded = b"PK\x03\x04embedded-jar-bytes";
        let resolved = find_agent_jar_with_embedded(None, &work, embedded).unwrap();
        let expected_cached = rewind_home
            .join("cache")
            .join("agent")
            .join(format!("rewind-agent-all-{}.jar", sha16_for(embedded)));
        assert_eq!(resolved, fs_canon(&expected_cached));
        assert_ne!(resolved, fs_canon(&stale_jar));
        assert_eq!(fs::read(&resolved).unwrap(), embedded);

        // Empty embedded jar with an isolated executable outside any Rewind source repo
        // returns Err(...) and never picks up <root>/stale_parent/rewind-agent-all.jar.
        let isolated_exe = root.path().join("isolated").join("bin").join("rewindjvm");
        let err = find_agent_jar_impl(None, &work, Some(&isolated_exe), &[]).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("could not locate rewind-agent.jar"),
            "unexpected error message: {msg}"
        );
    }

    #[test]
    fn find_agent_jar_respects_cli_env_embedded_and_repo_root_precedence() {
        let env_guard = EnvVarGuard::acquire(&["REWIND_HOME", "REWIND_AGENT_JAR"]);
        let root = TestTempDir::new("precedence");

        let rewind_home = root.path().join("rewind_home");
        let home_lib_jar = rewind_home.join("lib").join("rewind-agent-all.jar");
        write_fake_file(&home_lib_jar, b"home-lib-jar");
        env_guard.set("REWIND_HOME", &rewind_home);

        // Mock Rewind repo with both Cargo.toml and java/rewind-agent/build.gradle.kts markers.
        let mock_repo = root.path().join("mock_repo");
        write_fake_file(&mock_repo.join("Cargo.toml"), b"[workspace]\n");
        write_fake_file(
            &mock_repo.join("java/rewind-agent/build.gradle.kts"),
            b"plugins {}\n",
        );
        let mock_repo_jar = mock_repo.join("java/rewind-agent/build/libs/rewind-agent-all.jar");
        write_fake_file(&mock_repo_jar, b"mock-repo-jar");
        let mock_work = mock_repo.join("examples").join("demo");
        fs::create_dir_all(&mock_work).unwrap();

        // Directory with Cargo.toml and build/libs jar, but missing java/rewind-agent/build.gradle.kts,
        // must NOT be recognized as a Rewind repo root.
        let partial_repo = root.path().join("partial_repo");
        write_fake_file(&partial_repo.join("Cargo.toml"), b"[package]\n");
        write_fake_file(
            &partial_repo.join("java/rewind-agent/build/libs/rewind-agent-all.jar"),
            b"partial-repo-jar",
        );
        let partial_work = partial_repo.join("sub");
        fs::create_dir_all(&partial_work).unwrap();

        let env_jar = root.path().join("env-agent.jar");
        write_fake_file(&env_jar, b"env-jar");
        let cli_jar = root.path().join("cli-agent.jar");
        write_fake_file(&cli_jar, b"cli-jar");
        let embedded = b"PK\x03\x04embedded-precedence";
        let isolated_exe = root.path().join("isolated").join("bin").join("rewindjvm");

        env_guard.set("REWIND_AGENT_JAR", &env_jar);

        // 1. --agent-jar beats REWIND_AGENT_JAR, embedded, repo root, and REWIND_HOME/lib.
        let resolved = find_agent_jar_with_embedded(Some(&cli_jar), &mock_work, embedded).unwrap();
        assert_eq!(resolved, fs_canon(&cli_jar));

        // Non-existent --agent-jar fails fast even if REWIND_AGENT_JAR / embedded exist.
        let missing_cli = root.path().join("missing-cli.jar");
        let cli_err =
            find_agent_jar_with_embedded(Some(&missing_cli), &mock_work, embedded).unwrap_err();
        assert!(cli_err
            .to_string()
            .contains("specified --agent-jar does not exist"));

        // 2. REWIND_AGENT_JAR beats embedded, repo root, and REWIND_HOME/lib.
        let resolved = find_agent_jar_with_embedded(None, &mock_work, embedded).unwrap();
        assert_eq!(resolved, fs_canon(&env_jar));

        // Non-existent REWIND_AGENT_JAR fails fast even if embedded / repo root exist.
        let missing_env = root.path().join("missing-env.jar");
        env_guard.set("REWIND_AGENT_JAR", &missing_env);
        let env_err = find_agent_jar_with_embedded(None, &mock_work, embedded).unwrap_err();
        assert!(env_err
            .to_string()
            .contains("REWIND_AGENT_JAR does not exist"));

        // 3. Non-empty embedded jar beats repo root and REWIND_HOME/lib.
        env_guard.remove("REWIND_AGENT_JAR");
        let resolved = find_agent_jar_with_embedded(None, &mock_work, embedded).unwrap();
        let expected_cached = rewind_home
            .join("cache")
            .join("agent")
            .join(format!("rewind-agent-all-{}.jar", sha16_for(embedded)));
        assert_eq!(resolved, fs_canon(&expected_cached));

        // 4. When embedded is empty, mock Rewind repo root beats REWIND_HOME/lib.
        let resolved = find_agent_jar_with_embedded(None, &mock_work, &[]).unwrap();
        assert_eq!(resolved, fs_canon(&mock_repo_jar));

        // 5. Partial repo (missing java/rewind-agent/build.gradle.kts) is skipped; falls back to REWIND_HOME/lib.
        let resolved =
            find_agent_jar_impl(None, &partial_work, Some(&isolated_exe), &[]).unwrap();
        assert_eq!(resolved, fs_canon(&home_lib_jar));
    }

    pub(crate) fn write_cached_jdk_stub(
        toolchains_root: &Path,
        vendor: JdkVendor,
        version: u16,
        macos_bundle_layout: bool,
        reported_version: &str,
    ) -> PathBuf {
        use rewind_core::jdk_toolchain::{JdkSpec, JDK_MANIFEST_FILENAME};

        let spec = JdkSpec::new(vendor, version, JdkOs::host_default(), JdkArch::host_default());
        let install_dir = toolchains_root.join(spec.cache_key());
        fs::create_dir_all(&install_dir).unwrap();

        let manifest_json = format!(
            "{{\n  \"vendor\": \"{}\",\n  \"version\": {},\n  \"os\": \"{}\",\n  \"arch\": \"{}\",\n  \"sha256\": \"{}\",\n  \"source_url\": \"https://example.invalid/{}.tar.gz\",\n  \"fetched_at_utc\": \"2026-01-01T00:00:00Z\"\n}}\n",
            spec.vendor.as_str(),
            spec.version,
            spec.os.as_str(),
            spec.arch.as_str(),
            "a".repeat(64),
            spec.cache_key()
        );
        fs::write(install_dir.join(JDK_MANIFEST_FILENAME), manifest_json).unwrap();

        let java_exe = if macos_bundle_layout {
            install_dir.join("Contents/Home/bin/java")
        } else {
            install_dir.join("bin/java")
        };
        write_executable_java_stub(&java_exe, reported_version);
        java_exe
    }

    pub(crate) fn write_executable_java_stub(path: &Path, reported_version: &str) {
        let script = format!("#!/bin/sh\necho 'openjdk version \"{reported_version}\"' >&2\n");
        write_fake_file(path, script.as_bytes());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(path).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(path, perms).unwrap();
        }
    }

    #[test]
    fn resolve_cached_java_in_root_reports_actionable_fetch_hint_when_missing() {
        let root = TestTempDir::new("missing-jdk");

        let err_both_none = resolve_cached_java_in_root(root.path(), None, None)
            .unwrap_err()
            .to_string();
        assert!(
            err_both_none.contains("rewind setup jdk --vendor temurin --version 21"),
            "unexpected error: {err_both_none}"
        );

        let err_specific =
            resolve_cached_java_in_root(root.path(), Some(JdkVendor::Zulu), Some(17))
                .unwrap_err()
                .to_string();
        assert!(
            err_specific.contains("rewind setup jdk --vendor zulu --version 17"),
            "unexpected error: {err_specific}"
        );

        let err_vendor_only =
            resolve_cached_java_in_root(root.path(), Some(JdkVendor::Corretto), None)
                .unwrap_err()
                .to_string();
        assert!(
            err_vendor_only.contains("rewind setup jdk --vendor corretto --version 21"),
            "unexpected error: {err_vendor_only}"
        );

        let err_invalid_ver = resolve_cached_java_in_root(root.path(), None, Some(16))
            .unwrap_err()
            .to_string();
        assert!(
            err_invalid_ver.contains("unsupported JDK version 16"),
            "unexpected error: {err_invalid_ver}"
        );
    }

    #[test]
    fn resolve_cached_java_in_root_selects_matching_cached_toolchain() {
        let root = TestTempDir::new("cached-jdk");

        let zulu17 = write_cached_jdk_stub(root.path(), JdkVendor::Zulu, 17, false, "17.0.10");
        let zulu21 = write_cached_jdk_stub(root.path(), JdkVendor::Zulu, 21, false, "21.0.5");
        let temurin21 =
            write_cached_jdk_stub(root.path(), JdkVendor::Temurin, 21, true, "21.0.6");

        assert_eq!(
            resolve_cached_java_in_root(root.path(), Some(JdkVendor::Zulu), Some(17)).unwrap(),
            zulu17
        );
        assert_eq!(
            resolve_cached_java_in_root(root.path(), Some(JdkVendor::Zulu), None).unwrap(),
            zulu21
        );
        // When vendor is omitted, Temurin priority beats Zulu for the same version.
        assert_eq!(
            resolve_cached_java_in_root(root.path(), None, Some(21)).unwrap(),
            temurin21
        );
    }

    #[test]
    fn discover_jvm_env_with_toolchain_preserves_default_and_overrides_when_requested() {
        let env_guard = EnvVarGuard::acquire(&[
            "REWIND_TOOLCHAINS_DIR",
            "REWIND_HOME",
            "REWIND_AGENT_JAR",
            "JAVA_HOME",
            "PATH",
        ]);
        let root = TestTempDir::new("discover-toolchain");

        let default_java_home = root.path().join("system_jdk");
        let default_java = default_java_home.join("bin/java");
        write_executable_java_stub(&default_java, "17.0.99");

        let toolchains_dir = root.path().join("toolchains");
        let cached_zulu21 =
            write_cached_jdk_stub(&toolchains_dir, JdkVendor::Zulu, 21, false, "21.0.88");

        let fake_agent = root.path().join("agent.jar");
        write_fake_file(&fake_agent, b"PK\x03\x04agent");

        env_guard.set("JAVA_HOME", &default_java_home);
        env_guard.set("REWIND_TOOLCHAINS_DIR", &toolchains_dir);
        env_guard.remove("REWIND_AGENT_JAR");

        // Default behavior (None, None) delegates to discover_jvm_env using JAVA_HOME.
        let default_env =
            discover_jvm_env_with_toolchain(Some("."), Some(&fake_agent), None, None).unwrap();
        assert_eq!(default_env.java_exe, default_java);
        assert_eq!(default_env.java_version, "17.0.99");

        // Explicit toolchain overrides JAVA_HOME and queries version from cached executable.
        let cached_env = discover_jvm_env_with_toolchain(
            Some("."),
            Some(&fake_agent),
            Some(JdkVendor::Zulu),
            Some(21),
        )
        .unwrap();
        assert_eq!(cached_env.java_exe, cached_zulu21);
        assert_eq!(cached_env.java_version, "21.0.88");

        // Missing requested toolchain returns actionable error rather than falling back to JAVA_HOME.
        let err = discover_jvm_env_with_toolchain(
            Some("."),
            Some(&fake_agent),
            Some(JdkVendor::Corretto),
            Some(21),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("rewind setup jdk --vendor corretto --version 21"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn resolve_classpath_discovers_kotlin_and_sorted_custom_source_sets() {
        let env_guard = EnvVarGuard::acquire(&["CLASSPATH"]);
        env_guard.remove("CLASSPATH");

        let root = TestTempDir::new("resolve-cp-custom");
        let work = root.path();
        let agent_jar = work.join("rewind-agent-all.jar");
        write_fake_file(&agent_jar, b"PK\x03\x04agent");

        for rel in [
            "build/classes/java/test",
            "build/classes/java/main",
            "build/classes/java/integrationTest",
            "build/classes/java/functionalTest",
            "build/classes/kotlin/test",
            "build/classes/kotlin/main",
            "build/classes/kotlin/integrationTest",
        ] {
            fs::create_dir_all(work.join(rel)).unwrap();
        }

        let (entries, cp_str) = resolve_classpath(None, &agent_jar, work);
        assert_eq!(
            entries,
            vec![
                work.join("build/classes/java/test"),
                work.join("build/classes/kotlin/test"),
                work.join("build/classes/java/functionalTest"),
                work.join("build/classes/java/integrationTest"),
                work.join("build/classes/kotlin/integrationTest"),
                work.join("build/classes/java/main"),
                work.join("build/classes/kotlin/main"),
                work.join("."),
            ]
        );
        assert!(cp_str.contains("build/classes/java/functionalTest"));
        assert!(cp_str.contains("build/classes/java/integrationTest"));
        assert!(cp_str.contains("build/classes/kotlin/integrationTest"));
        assert!(cp_str.contains("build/classes/kotlin/test"));
        assert!(cp_str.contains("build/classes/kotlin/main"));

        // Explicit subproject --gradle-task resolves subproject classes dirs first.
        let sub_it = work.join("services/api/build/classes/java/integrationTest");
        let sub_main = work.join("services/api/build/classes/kotlin/main");
        fs::create_dir_all(&sub_it).unwrap();
        fs::create_dir_all(&sub_main).unwrap();
        let (task_entries, _) = resolve_classpath_with_gradle_task(
            None,
            &agent_jar,
            work,
            Some(":services:api:integrationTest"),
        );
        assert_eq!(task_entries[0], sub_it);
        assert_eq!(task_entries[1], sub_main);
    }

    #[cfg(unix)]
    #[test]
    fn gradle_probe_caches_by_build_and_properties() {
        use std::os::unix::fs::PermissionsExt;
        let _env_guard = EnvVarGuard::acquire(&["JAVA_HOME"]);
        let dir = TestTempDir::new("probe");
        let root = dir.path();
        fs::create_dir(root.join("sub")).unwrap();
        let wrapper = root.join("gradlew");
        // The jar must exist: a cached probe listing a vanished jar is re-probed.
        let lib_jar = root.join("lib.jar");
        fs::write(&lib_jar, b"").unwrap();
        fs::write(
            &wrapper,
            r#"#!/bin/sh
echo invoked >> count
echo 'REWIND_TEST_CLASSES_DIRS=/classes'
echo "REWIND_TEST_CLASSPATH=/classes:$(pwd -P)/lib.jar"
echo 'REWIND_TEST_JVM_ARGS_JSON=["-ea"]'
echo 'REWIND_TEST_SYSPROPS_JSON={"foo":"a=b"}'
echo 'REWIND_TEST_ENV_JSON={"X":"value"}'
echo 'REWIND_TEST_WORKING_DIR=/work'
echo 'REWIND_TEST_JAVA_EXE=/jdk/bin/java'
"#,
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        let run = |prop: &str| {
            resolve_launch(
                None,
                Path::new("/agent.jar"),
                root,
                Some(":sub:test"),
                &[prop.to_owned()],
                None,
                &ProbeContext::default(),
            )
            .unwrap()
        };
        let (entries, _, meta) = run("-Px=1");
        assert!(entries.contains(&fs_canon(&lib_jar)), "{entries:?}");
        assert_eq!(meta.environment["X"], "value");
        assert!(meta.jvm_args.contains(&"-Dfoo=a=b".into()));
        assert_eq!(meta.java_executable.unwrap(), Path::new("/jdk/bin/java"));
        run("-Px=1");
        assert_eq!(
            fs::read_to_string(root.join("count"))
                .unwrap()
                .lines()
                .count(),
            1
        );
        fs::write(root.join("sub/build.gradle.kts"), "changed").unwrap();
        run("-Px=1");
        run("-Px=2");
        assert_eq!(
            fs::read_to_string(root.join("count"))
                .unwrap()
                .lines()
                .count(),
            3
        );
    }

    #[cfg(unix)]
    #[test]
    fn gradle_probe_multiproject_selects_module_owning_target_class() {
        use std::os::unix::fs::PermissionsExt;
        let _env_guard = EnvVarGuard::acquire(&["JAVA_HOME"]);
        let dir = TestTempDir::new("probe-multi");
        let root = fs_canon(dir.path());
        let r = root.display();
        // Root and :b each have a `test` task; only :b has the target class compiled, and the
        // root project is printed last (the old parser let the last record win).
        let wrapper = root.join("gradlew");
        fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\n\
                 echo 'REWIND_TEST_TASK_PATH=:b:test'\n\
                 echo 'REWIND_TEST_PROJECT_DIR={r}/b'\n\
                 echo 'REWIND_TEST_CLASSES_DIRS={r}/b/classes'\n\
                 echo 'REWIND_TEST_CLASSPATH={r}/b/classes:/b-lib.jar'\n\
                 echo 'REWIND_TEST_TASK_PATH=:test'\n\
                 echo 'REWIND_TEST_PROJECT_DIR={r}'\n\
                 echo 'REWIND_TEST_CLASSES_DIRS={r}/classes'\n\
                 echo 'REWIND_TEST_CLASSPATH={r}/classes:/root-lib.jar'\n"
            ),
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        write_fake_file(&root.join("b/classes/p/BTest.class"), b"");
        let launch = |target: &str| {
            let ctx = ProbeContext::default();
            resolve_launch(None, Path::new("/agent.jar"), &root, None, &[], Some(target), &ctx)
        };
        let (entries, _, meta) = launch("p.BTest#m").unwrap();
        assert!(entries.contains(&PathBuf::from("/b-lib.jar")), "{entries:?}");
        assert!(!entries.contains(&PathBuf::from("/root-lib.jar")), "{entries:?}");
        assert!(meta.jvm_args.contains(&"-Drewind.gradleTask=:b:test".into()));
        // Replay passes the recorded full task path: still resolves :b:test.
        let (_, _, meta) = resolve_launch(
            None,
            Path::new("/agent.jar"),
            &root,
            Some(":b:test"),
            &[],
            Some("p.BTest#m"),
            &ProbeContext::default(),
        )
        .unwrap();
        assert!(meta.jvm_args.contains(&"-Drewind.gradleTask=:b:test".into()));
        assert!(meta.jvm_args.contains(&"-Drewind.classpathOrigin=gradle-probe".into()));
        // Not found anywhere: deterministic fallback to the root project's task.
        let (_, _, meta) = launch("p.Missing#m").unwrap();
        assert!(meta.jvm_args.contains(&"-Drewind.gradleTask=:test".into()));
        // Source present but not compiled: fail before launching, with the command to run.
        write_fake_file(&root.join("src/test/java/p/RootTest.java"), b"");
        let err = launch("p.RootTest#m").unwrap_err().to_string();
        assert!(err.contains("./gradlew :testClasses"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn gradle_probe_failure_errors_for_explicit_task_and_warns_otherwise() {
        use std::os::unix::fs::PermissionsExt;
        let _env_guard = EnvVarGuard::acquire(&["JAVA_HOME"]);
        let dir = TestTempDir::new("probe-fail");
        let root = fs_canon(dir.path());
        let wrapper = root.join("gradlew");
        fs::write(
            &wrapper,
            "#!/bin/sh\n\
             echo \"$JAVA_HOME\" > java_home.seen\n\
             echo 'FAILURE: Build failed with an exception.' >&2\n\
             echo '' >&2\n\
             echo '* What went wrong:' >&2\n\
             echo \"Task 'integrationTest' not found in project ':x'.\" >&2\n\
             exit 1\n",
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        let launch = |task: Option<&str>, ctx: &ProbeContext| {
            resolve_launch(None, Path::new("/agent.jar"), &root, task, &[], Some("p.T#m"), ctx)
        };
        // Explicit --gradle-task: hard error naming the task and Gradle's reason.
        let required = ProbeContext {
            task_required: true,
            java_home: Some(PathBuf::from("/jdks/temurin-21")),
            ..Default::default()
        };
        let err = launch(Some(":x:integrationTest"), &required)
            .unwrap_err()
            .to_string();
        assert!(err.contains("--gradle-task :x:integrationTest"), "{err}");
        assert!(err.contains("Task 'integrationTest' not found"), "{err}");
        // The probe ran under the requested JDK.
        assert_eq!(
            fs::read_to_string(root.join("java_home.seen")).unwrap().trim(),
            "/jdks/temurin-21"
        );
        // No task (or a recorded one on replay): heuristic classpath, no task stamped on it.
        for task in [None, Some(":x:integrationTest")] {
            let (_, _, meta) = launch(task, &ProbeContext::default()).unwrap();
            assert!(
                !meta.jvm_args.iter().any(|a| a.starts_with("-Drewind.gradleTask=")),
                "{:?}",
                meta.jvm_args
            );
            assert!(meta.jvm_args.contains(&"-Drewind.classpathOrigin=heuristic".into()));
        }
        assert_eq!(
            java_home_of(Path::new("/jdk/Contents/Home/bin/java")).as_deref(),
            Some(Path::new("/jdk/Contents/Home"))
        );
        assert_eq!(java_home_of(Path::new("/usr/local/java")), None);
    }

    #[cfg(unix)]
    #[test]
    fn maven_probe_selects_owning_module_for_target_with_duplicate_class() {
        use std::os::unix::fs::PermissionsExt;
        let env_guard = EnvVarGuard::acquire(&[
            "CLASSPATH",
            "REWIND_SKIP_MAVEN_PROBE",
            "REWIND_MVN_BIN",
        ]);
        env_guard.remove("CLASSPATH");
        env_guard.remove("REWIND_SKIP_MAVEN_PROBE");
        env_guard.remove("REWIND_MVN_BIN");

        let dir = TestTempDir::new("mvn-multi-target");
        let root = fs_canon(dir.path());
        write_fake_file(&root.join("pom.xml"), b"<project/>");
        write_fake_file(&root.join("services/mod-a/pom.xml"), b"<project/>");
        write_fake_file(&root.join("services/mod-b/pom.xml"), b"<project/>");

        write_fake_file(
            &root.join("services/mod-a/target/test-classes/com/acme/AlphaTest.class"),
            b"alpha",
        );
        write_fake_file(
            &root.join("services/mod-a/target/classes/com/acme/SharedHelper.class"),
            b"helper-a",
        );
        write_fake_file(
            &root.join("services/mod-b/target/test-classes/com/acme/BetaTest.class"),
            b"beta",
        );
        write_fake_file(
            &root.join("services/mod-b/target/classes/com/acme/SharedHelper.class"),
            b"helper-b",
        );

        let dep_a = root.join("deps/dep-a.jar");
        let dep_b = root.join("deps/dep-b.jar");
        write_fake_file(&dep_a, b"PK\x03\x04a");
        write_fake_file(&dep_b, b"PK\x03\x04b");

        let mvnw = root.join("mvnw");
        fs::write(
            &mvnw,
            format!(
                "#!/bin/sh\n\
                 pl=''\n\
                 out=''\n\
                 while [ \"$#\" -gt 0 ]; do\n\
                   case \"$1\" in\n\
                     -pl) pl=\"$2\"; shift 2 ;;\n\
                     -Dmdep.outputFile=*) out=\"${{1#-Dmdep.outputFile=}}\"; shift ;;\n\
                     *) shift ;;\n\
                   esac\n\
                 done\n\
                 case \"$pl\" in\n\
                   services/mod-a) printf '%s\\n' '{}' > \"$out\" ;;\n\
                   services/mod-b) printf '%s\\n' '{}' > \"$out\" ;;\n\
                   *) exit 2 ;;\n\
                 esac\n",
                dep_a.display(),
                dep_b.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&mvnw, fs::Permissions::from_mode(0o755)).unwrap();

        let (entries, _, meta) = resolve_launch(
            None,
            Path::new("/agent.jar"),
            &root,
            None,
            &[],
            Some("com.acme.AlphaTest#testOne"),
            &ProbeContext::default(),
        )
        .unwrap();

        assert!(meta
            .jvm_args
            .contains(&"-Drewind.classpathOrigin=maven-probe".to_string()));
        assert!(entries.contains(&root.join("services/mod-a/target/test-classes")));
        assert!(entries.contains(&root.join("services/mod-a/target/classes")));
        assert!(entries.contains(&dep_a));
        assert!(!entries.contains(&root.join("services/mod-b/target/test-classes")));
        assert!(!entries.contains(&root.join("services/mod-b/target/classes")));
        assert!(!entries.contains(&dep_b));

        let (heur_entries, _) = heuristic_classpath(
            None,
            Path::new("/agent.jar"),
            &root,
            None,
            Some("com.acme.AlphaTest#testOne"),
        );
        assert!(heur_entries.contains(&root.join("services/mod-a/target/test-classes")));
        assert!(!heur_entries.contains(&root.join("services/mod-b/target/test-classes")));
    }

    #[cfg(unix)]
    #[test]
    fn maven_probe_cache_invalidates_when_parent_pom_changes() {
        use std::os::unix::fs::PermissionsExt;
        let env_guard = EnvVarGuard::acquire(&[
            "CLASSPATH",
            "REWIND_SKIP_MAVEN_PROBE",
            "REWIND_MVN_BIN",
        ]);
        env_guard.remove("CLASSPATH");
        env_guard.remove("REWIND_SKIP_MAVEN_PROBE");
        env_guard.remove("REWIND_MVN_BIN");

        let dir = TestTempDir::new("mvn-pom-cache");
        let root = fs_canon(dir.path());
        let parent_pom = root.join("pom.xml");
        let child_dir = root.join("child");
        write_fake_file(&parent_pom, b"<project><version>1</version></project>");
        write_fake_file(&child_dir.join("pom.xml"), b"<project><artifactId>child</artifactId></project>");
        write_fake_file(
            &child_dir.join("target/test-classes/com/acme/ChildTest.class"),
            b"child",
        );
        let dep = root.join("dep.jar");
        write_fake_file(&dep, b"PK\x03\x04dep");

        let mvnw = root.join("mvnw");
        fs::write(
            &mvnw,
            format!(
                "#!/bin/sh\n\
                 echo invoked >> count\n\
                 out=''\n\
                 for arg in \"$@\"; do\n\
                   case \"$arg\" in\n\
                     -Dmdep.outputFile=*) out=\"${{arg#-Dmdep.outputFile=}}\" ;;\n\
                   esac\n\
                 done\n\
                 printf '%s\\n' '{}' > \"$out\"\n",
                dep.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&mvnw, fs::Permissions::from_mode(0o755)).unwrap();

        let h1 = maven_pom_chain_hash(&root, &child_dir);
        probe_maven_classpath(&root, Some("com.acme.ChildTest#m"), false).unwrap();
        probe_maven_classpath(&root, Some("com.acme.ChildTest#m"), false).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("count"))
                .unwrap()
                .lines()
                .count(),
            1
        );

        write_fake_file(&parent_pom, b"<project><version>2</version></project>");
        let h2 = maven_pom_chain_hash(&root, &child_dir);
        assert_ne!(h1, h2);
        probe_maven_classpath(&root, Some("com.acme.ChildTest#m"), false).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("count"))
                .unwrap()
                .lines()
                .count(),
            2
        );
    }

    #[cfg(unix)]
    #[test]
    fn maven_probe_surfaces_offline_failure_and_falls_back_in_resolve_launch() {
        use std::os::unix::fs::PermissionsExt;
        let env_guard = EnvVarGuard::acquire(&[
            "CLASSPATH",
            "REWIND_SKIP_MAVEN_PROBE",
            "REWIND_MVN_BIN",
        ]);
        env_guard.remove("CLASSPATH");
        env_guard.remove("REWIND_SKIP_MAVEN_PROBE");
        env_guard.remove("REWIND_MVN_BIN");

        let dir = TestTempDir::new("mvn-offline-fail");
        let root = fs_canon(dir.path());
        write_fake_file(&root.join("pom.xml"), b"<project/>");
        write_fake_file(
            &root.join("target/test-classes/com/acme/OfflineTest.class"),
            b"cls",
        );

        let mvnw = root.join("mvnw");
        fs::write(
            &mvnw,
            "#!/bin/sh\n\
             echo '[ERROR] Cannot access central in offline mode' >&2\n\
             exit 1\n",
        )
        .unwrap();
        fs::set_permissions(&mvnw, fs::Permissions::from_mode(0o755)).unwrap();

        let err = probe_maven_classpath(&root, Some("com.acme.OfflineTest#m"), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("mvn -o"), "{err}");
        assert!(err.contains("Cannot access central in offline mode"), "{err}");

        let (entries, _, meta) = resolve_launch(
            None,
            Path::new("/agent.jar"),
            &root,
            None,
            &[],
            Some("com.acme.OfflineTest#m"),
            &ProbeContext::default(),
        )
        .unwrap();
        assert!(meta
            .jvm_args
            .contains(&"-Drewind.classpathOrigin=heuristic".to_string()));
        assert!(entries.contains(&root.join("target/test-classes")));
    }

    #[test]
    fn maven_probe_errors_when_target_source_is_uncompiled() {
        let env_guard = EnvVarGuard::acquire(&[
            "CLASSPATH",
            "REWIND_SKIP_MAVEN_PROBE",
            "REWIND_MVN_BIN",
        ]);
        env_guard.remove("CLASSPATH");
        env_guard.remove("REWIND_SKIP_MAVEN_PROBE");
        env_guard.remove("REWIND_MVN_BIN");

        let dir = TestTempDir::new("mvn-uncompiled");
        let root = fs_canon(dir.path());
        write_fake_file(&root.join("pom.xml"), b"<project/>");
        write_fake_file(&root.join("mod-a/pom.xml"), b"<project/>");
        write_fake_file(
            &root.join("mod-a/src/test/java/com/acme/UncompiledTest.java"),
            b"class UncompiledTest {}",
        );

        let err = resolve_launch(
            None,
            Path::new("/agent.jar"),
            &root,
            None,
            &[],
            Some("com.acme.UncompiledTest#testRun"),
            &ProbeContext::default(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("mvn test-compile"), "{err}");
        assert!(err.contains("com.acme.UncompiledTest"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn gradle_args_in_probe_context_forward_properties_without_leaking_to_worker_jvm_args() {
        use std::os::unix::fs::PermissionsExt;
        let _env_guard = EnvVarGuard::acquire(&["JAVA_HOME"]);
        let dir = TestTempDir::new("probe-gradle-args");
        let root = fs_canon(dir.path());
        let wrapper = root.join("gradlew");
        let lib_jar = root.join("lib.jar");
        write_fake_file(&lib_jar, b"PK\x03\x04lib");
        fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$@\" > args.seen\n\
                 echo 'REWIND_TEST_TASK_PATH=:test'\n\
                 echo 'REWIND_TEST_CLASSES_DIRS={r}/classes'\n\
                 echo 'REWIND_TEST_CLASSPATH={r}/classes:{r}/lib.jar'\n",
                r = root.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();

        let ctx = ProbeContext {
            gradle_args: vec!["-Pfoo=bar".to_string(), "--offline".to_string()],
            ..Default::default()
        };
        let worker_args = vec!["-Xmx256m".to_string()];
        let (_, _, meta) = resolve_launch(
            None,
            Path::new("/agent.jar"),
            &root,
            None,
            &worker_args,
            Some("p.T#m"),
            &ctx,
        )
        .unwrap();

        let seen = fs::read_to_string(root.join("args.seen")).unwrap();
        assert!(seen.contains("-Pfoo=bar"), "{seen}");
        assert!(meta.jvm_args.contains(&"-Xmx256m".to_string()));
        assert!(!meta.jvm_args.iter().any(|a| a.contains("foo=bar")), "{:?}", meta.jvm_args);
        assert!(!meta.jvm_args.contains(&"--offline".to_string()), "{:?}", meta.jvm_args);
    }

    #[test]
    fn resolve_launch_preserves_repeated_two_token_add_opens_and_dedups_exact_pairs() {
        let env_guard = EnvVarGuard::acquire(&["CLASSPATH"]);
        env_guard.remove("CLASSPATH");

        let dir = TestTempDir::new("resolve-launch-add-opens");
        let root = fs_canon(dir.path());
        let agent_jar = root.join("agent.jar");
        write_fake_file(&agent_jar, b"PK\x03\x04agent");

        let args = vec![
            "--add-opens".to_string(),
            "java.base/java.lang=ALL-UNNAMED".to_string(),
            "--add-opens".to_string(),
            "java.base/java.util=ALL-UNNAMED".to_string(),
            "--add-opens".to_string(),
            "java.base/java.lang=ALL-UNNAMED".to_string(),
        ];

        let (_, _, meta) = resolve_launch(
            Some("."),
            &agent_jar,
            &root,
            None,
            &args,
            None,
            &ProbeContext::default(),
        )
        .unwrap();

        let pairs: Vec<(&str, &str)> = meta
            .jvm_args
            .windows(2)
            .filter(|w| w[0] == "--add-opens")
            .map(|w| (w[0].as_str(), w[1].as_str()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("--add-opens", "java.base/java.lang=ALL-UNNAMED"),
                ("--add-opens", "java.base/java.util=ALL-UNNAMED"),
            ]
        );
    }

    #[test]
    fn expand_java_classpath_wildcards_resolves_jar_and_uppercase_jar_only() {
        let dir = TestTempDir::new("cp-wildcard");
        let root = fs_canon(dir.path());
        let lib = root.join("lib");
        write_fake_file(&lib.join("b.JAR"), b"PK\x03\x04b");
        write_fake_file(&lib.join("a.jar"), b"PK\x03\x04a");
        write_fake_file(&lib.join("readme.txt"), b"not-a-jar");
        write_fake_file(&lib.join("nested/inner.jar"), b"PK\x03\x04nested");
        let agent = root.join("agent.jar");
        write_fake_file(&agent, b"PK\x03\x04agent");

        let expanded = expand_java_classpath_wildcards(
            &[PathBuf::from("lib/*"), PathBuf::from("missing/*")],
            &root,
        );
        assert_eq!(
            expanded,
            vec![
                lib.join("a.jar"),
                lib.join("b.JAR"),
                PathBuf::from("missing/*"),
            ]
        );

        let _env = EnvVarGuard::acquire(&["CLASSPATH"]);
        let env_cp = format!("{}:{}", lib.join("*").display(), agent.display());
        env::set_var("CLASSPATH", &env_cp);
        let (_, cp_str, _) = resolve_launch(
            None,
            &agent,
            &root,
            None,
            &[],
            None,
            &ProbeContext::default(),
        )
        .unwrap();
        let entries: Vec<PathBuf> = env::split_paths(&cp_str).collect();
        assert!(entries.contains(&lib.join("a.jar")), "{entries:?}");
        assert!(entries.contains(&lib.join("b.JAR")), "{entries:?}");
        assert!(
            !entries.iter().any(|p| p.to_string_lossy().ends_with('*')),
            "{entries:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn o_rust_08_resolve_launch_resolves_relative_classpath_entries_against_gradle_work_dir() {
        use std::os::unix::fs::PermissionsExt;

        let _env = EnvVarGuard::acquire(&["REWIND_SKIP_GRADLE_PROBE"]);
        _env.remove("REWIND_SKIP_GRADLE_PROBE");

        let dir = TestTempDir::new("o-rust-08-rel-cp");
        let root = fs_canon(dir.path());
        let sub = root.join("subproject");
        let agent = root.join("agent.jar");
        write_fake_file(&agent, b"PK\x03\x04agent");
        write_fake_file(&root.join("build/libs/wrong.jar"), b"cli-cwd-jar");
        write_fake_file(&sub.join("build/libs/app.jar"), b"gradle-workdir-jar");
        write_fake_file(&sub.join("custom/rel.jar"), b"custom-rel-jar");
        write_fake_file(&sub.join("build/classes/java/test/AppTest.class"), b"\xCA\xFE\xBA\xBE");

        let gradlew = root.join("gradlew");
        fs::write(
            &gradlew,
            format!(
                "#!/bin/sh\n\
                 echo 'REWIND_TEST_TASK_PATH=:subproject:test'\n\
                 echo 'REWIND_TEST_PROJECT_DIR={sub}'\n\
                 echo 'REWIND_TEST_WORKING_DIR={sub}'\n\
                 echo 'REWIND_TEST_CLASSES_DIRS=build/classes/java/test'\n\
                 echo 'REWIND_TEST_CLASSPATH=build/libs/app.jar:build/classes/java/test'\n\
                 echo 'REWIND_TEST_JVM_ARGS_JSON=[]'\n\
                 echo 'REWIND_TEST_SYSPROPS_JSON={{}}'\n",
                sub = sub.display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&gradlew, fs::Permissions::from_mode(0o755)).unwrap();

        let (probed_entries, probed_cp, meta) = resolve_launch(
            None,
            &agent,
            &root,
            Some(":subproject:test"),
            &[],
            None,
            &ProbeContext {
                no_cache: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(meta.working_dir.as_deref(), Some(sub.as_path()));
        assert!(probed_entries.iter().all(|p| p.is_absolute()), "{probed_entries:?}");
        assert!(
            probed_entries.contains(&sub.join("build/libs/app.jar")),
            "{probed_entries:?}"
        );
        assert!(
            probed_entries.contains(&sub.join("build/classes/java/test")),
            "{probed_entries:?}"
        );
        let cp_paths: Vec<PathBuf> = env::split_paths(&probed_cp).collect();
        assert!(cp_paths.iter().all(|p| p.is_absolute()), "{cp_paths:?}");
        assert!(cp_paths.contains(&sub.join("build/libs/app.jar")), "{cp_paths:?}");

        // Explicit relative --cp entry with Gradle working_dir also resolves against effective work_dir.
        let (cli_entries, cli_cp, _) = resolve_launch(
            Some("custom/rel.jar"),
            &agent,
            &root,
            Some(":subproject:test"),
            &[],
            None,
            &ProbeContext {
                no_cache: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(cli_entries, vec![sub.join("custom/rel.jar")]);
        let cli_cp_paths: Vec<PathBuf> = env::split_paths(&cli_cp).collect();
        assert!(cli_cp_paths.contains(&sub.join("custom/rel.jar")), "{cli_cp_paths:?}");
    }

    #[cfg(unix)]
    #[test]
    fn q_rust_02_resolve_launch_resolves_relative_argfile_against_effective_work_dir() {
        use std::os::unix::fs::PermissionsExt;

        let _env = EnvVarGuard::acquire(&["REWIND_SKIP_GRADLE_PROBE"]);
        _env.remove("REWIND_SKIP_GRADLE_PROBE");

        let dir = TestTempDir::new("q-rust-02-argfile");
        let root = fs_canon(dir.path());
        let sub = root.join("subproject");
        let agent = root.join("agent.jar");
        write_fake_file(&agent, b"PK\x03\x04agent");
        write_fake_file(&sub.join("build/classes/java/test/AppTest.class"), b"\xCA\xFE\xBA\xBE");
        write_fake_file(&sub.join("options.args"), b"-Xmx256m\n");
        write_fake_file(&sub.join("probe.args"), b"-DfromProbe=1\n");

        let gradlew = root.join("gradlew");
        fs::write(
            &gradlew,
            format!(
                "#!/bin/sh\n\
                 echo 'REWIND_TEST_TASK_PATH=:subproject:test'\n\
                 echo 'REWIND_TEST_PROJECT_DIR={sub}'\n\
                 echo 'REWIND_TEST_WORKING_DIR={sub}'\n\
                 echo 'REWIND_TEST_CLASSES_DIRS=build/classes/java/test'\n\
                 echo 'REWIND_TEST_CLASSPATH=build/classes/java/test'\n\
                 echo 'REWIND_TEST_JVM_ARGS_JSON=[\"@probe.args\"]'\n\
                 echo 'REWIND_TEST_SYSPROPS_JSON={{}}'\n",
                sub = sub.display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&gradlew, fs::Permissions::from_mode(0o755)).unwrap();

        let cli_args = vec![
            "@options.args".to_string(),
            "@probe.args".to_string(),
            "@/tmp/rewind-123-0-abcd000011112222.args".to_string(),
        ];
        let (_, _, meta) = resolve_launch(
            None,
            &agent,
            &root,
            Some(":subproject:test"),
            &cli_args,
            None,
            &ProbeContext {
                no_cache: true,
                ..Default::default()
            },
        )
        .unwrap();

        let expected_opt = format!("@{}", sub.join("options.args").display());
        let expected_probe = format!("@{}", sub.join("probe.args").display());
        assert!(meta.jvm_args.contains(&expected_opt), "{:?}", meta.jvm_args);
        assert_eq!(
            meta.jvm_args.iter().filter(|a| *a == &expected_probe).count(),
            1,
            "resolved probe.args and cli @probe.args must deduplicate: {:?}",
            meta.jvm_args
        );
        assert!(
            meta.jvm_args
                .contains(&"@/tmp/rewind-123-0-abcd000011112222.args".to_string()),
            "{:?}",
            meta.jvm_args
        );
    }

    #[test]
    fn r_rust_01_resolve_jvm_argfile_resolves_relative_user_rewind_named_argfile() {
        let dir = TestTempDir::new("r-rust-01-argfile");
        let sub = dir.path().join("subproject");
        write_fake_file(&sub.join("rewind-custom.args"), b"-Xmx256m\n");
        let real_rewind_cp = dir.path().join("rewind-123-0-abcd000011112222.args");
        write_fake_file(&real_rewind_cp, b"-cp \"/opt/a.jar\"\n");

        assert_eq!(
            resolve_jvm_argfile_token_against_base("@rewind-custom.args", &sub),
            format!("@{}", sub.join("rewind-custom.args").display())
        );
        assert_eq!(
            resolve_jvm_argfile_token_against_base("@rewind-missing.args", &sub),
            format!("@{}", sub.join("rewind-missing.args").display())
        );
        let abs_rewind = format!("@{}", real_rewind_cp.display());
        assert_eq!(
            resolve_jvm_argfile_token_against_base(&abs_rewind, &sub),
            abs_rewind
        );
        assert_eq!(resolve_jvm_argfile_token_against_base("-Xmx512m", &sub), "-Xmx512m");
        assert_eq!(resolve_jvm_argfile_token_against_base("@", &sub), "@");
    }

    #[test]
    fn s_rust_02_resolve_jvm_input_token_resolves_relative_javaagent_preserving_opts() {
        let dir = TestTempDir::new("s-rust-02-javaagent-token");
        let sub = dir.path().join("subproject");
        std::fs::create_dir_all(&sub).unwrap();

        assert_eq!(
            resolve_jvm_input_token_against_base("-javaagent:agents/custom.jar=k=v,a=b/c", &sub),
            format!("-javaagent:{}=k=v,a=b/c", sub.join("agents/custom.jar").display())
        );
        assert_eq!(
            resolve_jvm_input_token_against_base("-javaagent:agents/plain.jar", &sub),
            format!("-javaagent:{}", sub.join("agents/plain.jar").display())
        );
        let abs_agent = format!("-javaagent:{}=opt", dir.path().join("abs.jar").display());
        assert_eq!(
            resolve_jvm_input_token_against_base(&abs_agent, &sub),
            abs_agent
        );
        assert_eq!(
            resolve_jvm_input_token_against_base("-javaagent:=opt", &sub),
            "-javaagent:=opt"
        );
    }

    #[test]
    fn t_rust_01_resolve_jvm_input_token_resolves_relative_class_summary_file() {
        let dir = TestTempDir::new("t-rust-01-class-summary-token");
        let sub = dir.path().join("subproject");
        std::fs::create_dir_all(&sub).unwrap();

        assert_eq!(
            resolve_jvm_input_token_against_base("-Drewind.classSummaryFile=summaries/app.bin", &sub),
            format!(
                "-Drewind.classSummaryFile={}",
                sub.join("summaries/app.bin").display()
            )
        );
        let abs = format!(
            "-Drewind.classSummaryFile={}",
            dir.path().join("abs.bin").display()
        );
        assert_eq!(resolve_jvm_input_token_against_base(&abs, &sub), abs);
        assert_eq!(
            resolve_jvm_input_token_against_base("-Drewind.classSummaryFile=", &sub),
            "-Drewind.classSummaryFile="
        );
    }

    #[test]
    fn u_rust_02_u_rust_03_resolve_jvm_input_token_resolves_bootclasspath_and_agentpath() {
        let dir = TestTempDir::new("u-rust-02-03-token");
        let sub = dir.path().join("subproject");
        std::fs::create_dir_all(&sub).unwrap();

        let joined_rel = env::join_paths(["boot/a.jar", "boot/classes"])
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let expected_joined = env::join_paths([sub.join("boot/a.jar"), sub.join("boot/classes")])
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            resolve_jvm_input_token_against_base(&format!("-Xbootclasspath/a:{joined_rel}"), &sub),
            format!("-Xbootclasspath/a:{expected_joined}")
        );
        assert_eq!(
            resolve_jvm_input_token_against_base("-Xbootclasspath/p:boot/p.jar", &sub),
            format!("-Xbootclasspath/p:{}", sub.join("boot/p.jar").display())
        );
        assert_eq!(
            resolve_jvm_input_token_against_base("-Xbootclasspath:boot/b.jar", &sub),
            format!("-Xbootclasspath:{}", sub.join("boot/b.jar").display())
        );
        assert_eq!(
            resolve_jvm_input_token_against_base("-Xbootclasspath/a:", &sub),
            "-Xbootclasspath/a:"
        );
        assert_eq!(
            resolve_jvm_input_token_against_base("-agentpath:native/libagent.so=opt=1", &sub),
            format!(
                "-agentpath:{}=opt=1",
                sub.join("native/libagent.so").display()
            )
        );
        assert_eq!(
            resolve_jvm_input_token_against_base("-agentpath:=opt", &sub),
            "-agentpath:=opt"
        );
    }

    #[test]
    fn v_rust_03_resolve_jvm_input_tokens_resolves_module_path_forms() {
        let dir = TestTempDir::new("v-rust-03-token");
        let sub = dir.path().join("subproject");
        std::fs::create_dir_all(&sub).unwrap();

        let joined_rel = env::join_paths(["mods/a.jar", "mods/exploded"])
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let expected_joined = env::join_paths([sub.join("mods/a.jar"), sub.join("mods/exploded")])
            .unwrap()
            .to_string_lossy()
            .into_owned();

        let tokens = vec![
            format!("--module-path={joined_rel}"),
            "--module-path".to_string(),
            "mods/two.jar".to_string(),
            "-p".to_string(),
            joined_rel.clone(),
            "--upgrade-module-path=up/u1.jar".to_string(),
            "--upgrade-module-path".to_string(),
            "up/u2.jar".to_string(),
        ];
        let resolved = resolve_jvm_input_tokens_against_base(&tokens, &sub);
        assert_eq!(
            resolved,
            vec![
                format!("--module-path={expected_joined}"),
                "--module-path".to_string(),
                sub.join("mods/two.jar").to_string_lossy().into_owned(),
                "-p".to_string(),
                expected_joined,
                format!("--upgrade-module-path={}", sub.join("up/u1.jar").display()),
                "--upgrade-module-path".to_string(),
                sub.join("up/u2.jar").to_string_lossy().into_owned(),
            ]
        );
    }

    #[test]
    fn w_rust_01_resolve_jvm_input_tokens_resolves_patch_module_forms() {
        let dir = TestTempDir::new("w-rust-01-token");
        let sub = dir.path().join("subproject");
        let abs_dir = dir.path().join("abs_patch");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&abs_dir).unwrap();

        let joined_rel = env::join_paths(["patches/a.jar", "patches/dir"])
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let expected_joined = env::join_paths([sub.join("patches/a.jar"), sub.join("patches/dir")])
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let mixed_rel_abs = env::join_paths([Path::new("patches/c.jar"), abs_dir.as_path()])
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let expected_mixed = env::join_paths([sub.join("patches/c.jar"), abs_dir.clone()])
            .unwrap()
            .to_string_lossy()
            .into_owned();

        let tokens = vec![
            format!("--patch-module=java.base={joined_rel}"),
            "--patch-module".to_string(),
            "java.sql=patches/b.jar".to_string(),
            "--patch-module".to_string(),
            format!("java.xml={mixed_rel_abs}"),
            "--patch-module=malformed".to_string(),
        ];
        let resolved = resolve_jvm_input_tokens_against_base(&tokens, &sub);
        assert_eq!(
            resolved,
            vec![
                format!("--patch-module=java.base={expected_joined}"),
                "--patch-module".to_string(),
                format!("java.sql={}", sub.join("patches/b.jar").display()),
                "--patch-module".to_string(),
                format!("java.xml={expected_mixed}"),
                "--patch-module=malformed".to_string(),
            ]
        );
    }

    #[test]
    fn x_rust_01_resolve_jvm_input_token_resolves_relative_vm_options_file() {
        let dir = TestTempDir::new("x-rust-01-vm-options-token");
        let sub = dir.path().join("subproject");
        std::fs::create_dir_all(&sub).unwrap();

        assert_eq!(
            resolve_jvm_input_token_against_base("-XX:VMOptionsFile=conf/vm.options", &sub),
            format!(
                "-XX:VMOptionsFile={}",
                sub.join("conf/vm.options").display()
            )
        );
        let abs = format!(
            "-XX:VMOptionsFile={}",
            dir.path().join("abs.vmopts").display()
        );
        assert_eq!(resolve_jvm_input_token_against_base(&abs, &sub), abs);
        assert_eq!(
            resolve_jvm_input_token_against_base("-XX:VMOptionsFile=", &sub),
            "-XX:VMOptionsFile="
        );
        assert_eq!(
            resolve_jvm_input_tokens_against_base(
                &[
                    "-Xmx256m".to_string(),
                    "-XX:VMOptionsFile=conf/app.vmopts".to_string()
                ],
                &sub
            ),
            vec![
                "-Xmx256m".to_string(),
                format!("-XX:VMOptionsFile={}", sub.join("conf/app.vmopts").display())
            ]
        );
    }

    #[test]
    fn y_rust_03_resolve_jvm_input_token_resolves_relative_xx_flags() {
        let dir = TestTempDir::new("y-rust-03-xx-flags-token");
        let sub = dir.path().join("subproject");
        std::fs::create_dir_all(&sub).unwrap();

        assert_eq!(
            resolve_jvm_input_token_against_base("-XX:Flags=conf/app.flags", &sub),
            format!("-XX:Flags={}", sub.join("conf/app.flags").display())
        );
        let abs = format!("-XX:Flags={}", dir.path().join("abs.flags").display());
        assert_eq!(resolve_jvm_input_token_against_base(&abs, &sub), abs);
        assert_eq!(
            resolve_jvm_input_token_against_base("-XX:Flags=", &sub),
            "-XX:Flags="
        );
        assert_eq!(
            resolve_jvm_input_tokens_against_base(
                &[
                    "-Xmx256m".to_string(),
                    "-XX:Flags=conf/app.flags".to_string(),
                ],
                &sub
            ),
            vec![
                "-Xmx256m".to_string(),
                format!("-XX:Flags={}", sub.join("conf/app.flags").display()),
            ]
        );
    }

    #[test]
    fn ah_rust_12_agent_cache_verifies_full_sha256_and_uses_unique_temp_files() {
        let dir = TestTempDir::new("ah-rust-12-agent-cache");
        let cache_dir = dir.path().join("cache");
        std::fs::create_dir_all(&cache_dir).unwrap();

        let payload = b"PK\x03\x04valid-agent-jar-contents-1234567890".to_vec();
        let digest = sha256_hex(&payload);
        let sha16 = &digest[..16];
        let target = cache_dir.join(format!("rewind-agent-all-{sha16}.jar"));

        // Seed a corrupted cached file of the EXACT SAME BYTE LENGTH as `payload`.
        let corrupted = vec![b'X'; payload.len()];
        assert_eq!(corrupted.len(), payload.len());
        std::fs::write(&target, &corrupted).unwrap();

        let out = extract_embedded_agent_jar(&payload, &cache_dir).unwrap();
        assert_eq!(out, fs_canon(&target));
        assert_eq!(
            std::fs::read(&out).unwrap(),
            payload,
            "same-length corrupted cached jar must be replaced with valid bytes"
        );

        // Second extraction is a valid SHA-256 cache hit and leaves no `.tmp` files behind.
        let out2 = extract_embedded_agent_jar(&payload, &cache_dir).unwrap();
        assert_eq!(out2, out);

        // Concurrent extractions in the same process must not collide on temp file names.
        let concurrent_dir = dir.path().join("concurrent");
        std::thread::scope(|scope| {
            for _ in 0..8 {
                let p = payload.as_slice();
                let cd = concurrent_dir.as_path();
                scope.spawn(move || {
                    let extracted = extract_embedded_agent_jar(p, cd).unwrap();
                    assert_eq!(std::fs::read(&extracted).unwrap(), p);
                });
            }
        });
        let tmp_leftovers: Vec<_> = std::fs::read_dir(&concurrent_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(tmp_leftovers.is_empty(), "{tmp_leftovers:?}");
    }
}
