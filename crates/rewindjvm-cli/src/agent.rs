use anyhow::{bail, Context, Result};
use rewind_core::hash::sha256_hex;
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
                return Ok(cand);
            }
        }
    }
    bail!("could not locate 'java' executable (checked JAVA_HOME/bin/java and PATH)")
}

pub fn query_java_version(java_exe: &Path) -> Result<String> {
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

pub fn find_agent_jar(cli_agent_jar: Option<&Path>, start_dir: &Path) -> Result<PathBuf> {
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

    let mut roots = vec![start_dir.to_path_buf()];
    if let Ok(exe) = env::current_exe() {
        if let Some(p) = exe.parent() {
            roots.push(p.to_path_buf());
        }
    }

    let rel_candidates = [
        "java/rewind-agent/build/libs/rewind-agent-all.jar",
        "java/rewind-agent/build/libs/rewind-agent.jar",
        "rewind-agent-all.jar",
        "rewind-agent.jar",
    ];

    for root in roots {
        let mut cur = Some(root.as_path());
        while let Some(dir) = cur {
            for rel in rel_candidates {
                let cand = dir.join(rel);
                if cand.is_file() {
                    return Ok(fs_canon(&cand));
                }
            }
            cur = dir.parent();
        }
    }

    // Check embedded agent jar before ~/.rewind/lib so upgraded standalone binaries
    // always use their matching bundled agent unless overridden locally.
    if !EMBEDDED_AGENT_JAR.is_empty() {
        let cache_dir = rewind_home_dir()
            .unwrap_or_else(|| env::temp_dir().join("rewind"))
            .join("cache");
        return extract_embedded_agent_jar(EMBEDDED_AGENT_JAR, &cache_dir);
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

    if let Ok(exe) = env::current_exe() {
        if let Some(prefix) = exe.parent().and_then(|p| p.parent()) {
            for name in ["rewind-agent-all.jar", "rewind-agent.jar"] {
                let cand = prefix.join("lib").join(name);
                if cand.is_file() {
                    return Ok(fs_canon(&cand));
                }
            }
        }
    }

    bail!(
        "could not locate rewind-agent.jar (checked --agent-jar, REWIND_AGENT_JAR, ~/.rewind/lib/rewind-agent-all.jar, and java/rewind-agent/build/libs/rewind-agent-all.jar)"
    )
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

pub fn extract_embedded_agent_jar(bytes: &[u8], cache_dir: &Path) -> Result<PathBuf> {
    if bytes.is_empty() {
        bail!("embedded rewind-agent-all.jar is empty");
    }
    let digest = sha256_hex(bytes);
    let target = cache_dir.join(format!("rewind-agent-all-{digest}.jar"));
    if let Ok(meta) = fs::metadata(&target) {
        if meta.is_file() && meta.len() == bytes.len() as u64 {
            return Ok(fs_canon(&target));
        }
    }
    fs::create_dir_all(cache_dir)
        .with_context(|| format!("failed to create agent cache dir {}", cache_dir.display()))?;
    let tmp = cache_dir.join(format!(
        "rewind-agent-all-{digest}.{}.tmp",
        std::process::id()
    ));
    fs::write(&tmp, bytes)
        .with_context(|| format!("failed to write temporary agent jar {}", tmp.display()))?;
    if let Err(err) = fs::rename(&tmp, &target) {
        if target.is_file() {
            let _ = fs::remove_file(&tmp);
            return Ok(fs_canon(&target));
        }
        let _ = fs::remove_file(&tmp);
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

pub fn resolve_classpath(cli_cp: Option<&str>, agent_jar: &Path, work_dir: &Path) -> (Vec<PathBuf>, String) {
    let raw_cp = cli_cp
        .map(str::to_string)
        .or_else(|| env::var("CLASSPATH").ok().filter(|s| !s.trim().is_empty()));

    let mut entries: Vec<PathBuf> = Vec::new();
    if let Some(cp) = raw_cp {
        for part in env::split_paths(&cp) {
            if !part.as_os_str().is_empty() {
                entries.push(part);
            }
        }
    } else {
        for default_rel in [
            "build/classes/java/test",
            "build/classes/java/main",
            "target/test-classes",
            "target/classes",
            ".",
        ] {
            let p = work_dir.join(default_rel);
            if p.exists() {
                entries.push(p);
            }
        }
        if entries.is_empty() {
            entries.push(work_dir.to_path_buf());
        }
    }

    let mut full_cp_entries = entries.clone();
    let agent_canon = fs_canon(agent_jar);
    if !full_cp_entries.iter().any(|p| fs_canon(p) == agent_canon) {
        full_cp_entries.push(agent_canon);
    }

    let cp_str = env::join_paths(&full_cp_entries)
        .map(|os| os.to_string_lossy().into_owned())
        .unwrap_or_else(|_| {
            full_cp_entries
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(":")
        });

    (entries, cp_str)
}

pub fn discover_jvm_env(
    cli_cp: Option<&str>,
    cli_agent_jar: Option<&Path>,
) -> Result<DiscoveredJvmEnv> {
    let work_dir = env::current_dir().context("failed to determine current working directory")?;
    let java_exe = find_java_executable()?;
    let java_version = query_java_version(&java_exe)?;
    let agent_jar = find_agent_jar(cli_agent_jar, &work_dir)?;
    let (classpath_entries, classpath_string) =
        resolve_classpath(cli_cp, &agent_jar, &work_dir);

    Ok(DiscoveredJvmEnv {
        java_exe,
        java_version,
        agent_jar,
        classpath_entries,
        classpath_string,
        work_dir,
    })
}

fn fs_canon(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_embedded_agent_jar_writes_content_addressed_cache_file() {
        let dir = std::env::temp_dir().join(format!(
            "rewind-agent-extract-test-{}-{}",
            std::process::id(),
            sha256_hex(b"seed")
        ));
        let _ = fs::remove_dir_all(&dir);
        let cache_dir = dir.join("cache");
        let payload = b"PK\x03\x04fake-agent-jar-bytes";

        let extracted = extract_embedded_agent_jar(payload, &cache_dir).unwrap();
        let expected_name = format!("rewind-agent-all-{}.jar", sha256_hex(payload));
        assert_eq!(
            extracted.file_name().and_then(|n| n.to_str()),
            Some(expected_name.as_str())
        );
        assert_eq!(fs::read(&extracted).unwrap(), payload);

        // Second call reuses the cached file cleanly.
        let extracted_again = extract_embedded_agent_jar(payload, &cache_dir).unwrap();
        assert_eq!(extracted, extracted_again);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_embedded_agent_jar_rejects_empty_bytes() {
        let dir = std::env::temp_dir().join("rewind-agent-empty-test");
        assert!(extract_embedded_agent_jar(&[], &dir).is_err());
    }
}
