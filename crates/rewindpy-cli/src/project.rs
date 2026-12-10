use anyhow::{bail, Context, Result};
use clap::ValueEnum;
use serde::Deserialize;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum RunnerMode {
    Auto,
    Pytest,
    Script,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub enum PreemptOn {
    #[default]
    #[value(name = "shared-op", alias = "shared_op")]
    SharedOp,
    Line,
    Instruction,
}

impl PreemptOn {
    pub fn as_str(self) -> &'static str {
        match self {
            PreemptOn::SharedOp => "shared-op",
            PreemptOn::Line => "line",
            PreemptOn::Instruction => "instruction",
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct RewindPyToolConfig {
    pub python: Option<String>,
    pub venv: Option<String>,
    pub runner: Option<String>,
    pub preempt_on: Option<String>,
    pub target: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct PyProjectToml {
    tool: Option<PyProjectTool>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct PyProjectTool {
    rewindpy: Option<RewindPyToolConfig>,
}

#[derive(Clone, Debug)]
pub struct DiscoveredPyProject {
    pub project_root: PathBuf,
    pub tool_config: RewindPyToolConfig,
    pub python_exe: PathBuf,
    pub venv_dir: Option<PathBuf>,
    pub python_version: String,
    pub pythonpath_entries: Vec<PathBuf>,
}

pub fn find_project_root(start_dir: &Path, target_hint: Option<&str>) -> PathBuf {
    if let Some(hint) = target_hint {
        let file_part = hint.split("::").next().unwrap_or(hint);
        let p = Path::new(file_part);
        let abs = if p.is_absolute() {
            p.to_path_buf()
        } else {
            start_dir.join(p)
        };
        let search_start = if abs.is_file() {
            abs.parent().unwrap_or(start_dir).to_path_buf()
        } else if abs.is_dir() {
            abs
        } else {
            start_dir.to_path_buf()
        };
        if let Some(found) = walk_up_for_pyproject(&search_start) {
            return found;
        }
    }
    walk_up_for_pyproject(start_dir).unwrap_or_else(|| start_dir.to_path_buf())
}

fn walk_up_for_pyproject(start: &Path) -> Option<PathBuf> {
    let mut cur = Some(start);
    while let Some(dir) = cur {
        if dir.join("pyproject.toml").is_file() || dir.join("uv.lock").is_file() {
            return Some(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    None
}

pub fn load_tool_config(pyproject_path: &Path) -> RewindPyToolConfig {
    let Ok(text) = fs::read_to_string(pyproject_path) else {
        return RewindPyToolConfig::default();
    };
    let parsed: PyProjectToml = toml::from_str(&text).unwrap_or_default();
    parsed
        .tool
        .and_then(|t| t.rewindpy)
        .unwrap_or_default()
}

pub fn find_repo_python_src(project_root: &Path) -> Option<PathBuf> {
    let mut roots = vec![project_root.to_path_buf()];
    if let Ok(cwd) = env::current_dir() {
        roots.push(cwd);
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(p) = exe.parent() {
            roots.push(p.to_path_buf());
        }
    }

    for start in roots {
        let mut cur = Some(start.as_path());
        while let Some(dir) = cur {
            let candidate = dir.join("python").join("src");
            if candidate.join("rewindpy").join("worker.py").is_file() {
                return Some(candidate);
            }
            cur = dir.parent();
        }
    }
    None
}

fn resolve_venv_python(venv_path: &Path) -> Result<(PathBuf, Option<PathBuf>)> {
    if !venv_path.exists() {
        bail!(
            "virtualenv path does not exist: {}",
            venv_path.display()
        );
    }
    if venv_path.is_file() {
        let inferred_venv = venv_path
            .parent()
            .and_then(|bin_dir| {
                let name = bin_dir.file_name().and_then(|s| s.to_str())?;
                if name == "bin" || name.eq_ignore_ascii_case("scripts") {
                    bin_dir.parent().map(Path::to_path_buf)
                } else {
                    None
                }
            });
        return Ok((venv_path.to_path_buf(), inferred_venv));
    }
    if venv_path.is_dir() {
        for rel in ["bin/python", "bin/python3", "Scripts/python.exe"] {
            let cand = venv_path.join(rel);
            if cand.is_file() {
                return Ok((cand, Some(venv_path.to_path_buf())));
            }
        }
        bail!(
            "could not find python executable inside virtualenv {} (checked bin/python, bin/python3, Scripts/python.exe)",
            venv_path.display()
        );
    }
    bail!(
        "virtualenv path is neither a directory nor a file: {}",
        venv_path.display()
    )
}

pub fn discover_python_executable(
    cli_python: Option<&Path>,
    cli_venv: Option<&Path>,
    project_root: &Path,
    tool_cfg: &RewindPyToolConfig,
) -> Result<(PathBuf, Option<PathBuf>)> {
    if let Some(p) = cli_python {
        return Ok((p.to_path_buf(), cli_venv.map(Path::to_path_buf)));
    }
    if let Some(venv) = cli_venv {
        return resolve_venv_python(venv);
    }
    if let Ok(env_venv) = env::var("REWIND_VENV") {
        if !env_venv.trim().is_empty() {
            return resolve_venv_python(Path::new(&env_venv));
        }
    }
    if let Some(ref cfg_py) = tool_cfg.python {
        let p = PathBuf::from(cfg_py);
        let resolved = if p.is_relative() {
            project_root.join(p)
        } else {
            p
        };
        if resolved.exists() {
            return Ok((resolved, None));
        }
    }
    if let Some(ref cfg_venv) = tool_cfg.venv {
        let p = PathBuf::from(cfg_venv);
        let resolved = if p.is_relative() {
            project_root.join(p)
        } else {
            p
        };
        if resolved.exists() {
            return resolve_venv_python(&resolved);
        }
    }
    for rel in [".venv/bin/python", ".venv/bin/python3", ".venv/Scripts/python.exe"] {
        let cand = project_root.join(rel);
        if cand.is_file() {
            return Ok((cand, Some(project_root.join(".venv"))));
        }
    }
    if let Ok(venv) = env::var("VIRTUAL_ENV") {
        let venv_path = PathBuf::from(venv);
        for rel in ["bin/python", "bin/python3", "Scripts/python.exe"] {
            let cand = venv_path.join(rel);
            if cand.is_file() {
                return Ok((cand, Some(venv_path)));
            }
        }
    }
    for name in ["python3", "python"] {
        if let Some(found) = find_on_path(name) {
            return Ok((found, None));
        }
    }
    bail!(
        "could not locate a Python interpreter (checked --python, --venv, REWIND_VENV, pyproject.toml, .venv, VIRTUAL_ENV, PATH)"
    )
}

fn find_on_path(bin: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let cand = dir.join(bin);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

pub fn query_python_version_and_rewindpy(python_exe: &Path) -> Result<(String, bool)> {
    let out = Command::new(python_exe)
        .args([
            "-c",
            "import sys, importlib.util; print(f'{sys.version_info[0]}.{sys.version_info[1]}.{sys.version_info[2]}'); print('1' if importlib.util.find_spec('rewindpy') is not None else '0')",
        ])
        .output()
        .with_context(|| format!("failed to run {}", python_exe.display()))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!(
            "python interpreter {} failed version probe: {}",
            python_exe.display(),
            stderr.trim()
        );
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut lines = stdout.lines();
    let version = lines.next().unwrap_or("3.12.0").trim().to_string();
    let has_rewindpy = lines.next().map(|l| l.trim() == "1").unwrap_or(false);
    Ok((version, has_rewindpy))
}

pub fn discover_project(
    cli_python: Option<&Path>,
    cli_venv: Option<&Path>,
    target_hint: Option<&str>,
) -> Result<DiscoveredPyProject> {
    let cwd = env::current_dir().context("failed to determine current working directory")?;
    let project_root = find_project_root(&cwd, target_hint);
    let pyproject = project_root.join("pyproject.toml");
    let tool_config = if pyproject.is_file() {
        load_tool_config(&pyproject)
    } else {
        RewindPyToolConfig::default()
    };

    let (python_exe, venv_dir) =
        discover_python_executable(cli_python, cli_venv, &project_root, &tool_config)?;
    let (python_version, has_rewindpy) = query_python_version_and_rewindpy(&python_exe)?;

    let mut pythonpath_entries = vec![project_root.clone()];
    if !has_rewindpy {
        if let Some(repo_py_src) = find_repo_python_src(&project_root) {
            pythonpath_entries.push(repo_py_src);
        }
    }

    Ok(DiscoveredPyProject {
        project_root,
        tool_config,
        python_exe,
        venv_dir,
        python_version,
        pythonpath_entries,
    })
}

pub fn classify_target_kind(
    runner_mode: RunnerMode,
    tool_cfg: &RewindPyToolConfig,
    project_root: &Path,
    target: &str,
) -> String {
    match runner_mode {
        RunnerMode::Pytest => return "pytest".to_string(),
        RunnerMode::Script => return "script".to_string(),
        RunnerMode::Auto => {}
    }

    if let Some(ref cfg_runner) = tool_cfg.runner {
        if cfg_runner == "pytest" || cfg_runner == "script" {
            return cfg_runner.clone();
        }
    }

    if target.contains("::") {
        return "pytest".to_string();
    }

    let path_part = target.split("::").next().unwrap_or(target);
    let candidate = project_root.join(path_part);
    if candidate.is_dir() {
        return "pytest".to_string();
    }

    let file_name = Path::new(path_part)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if file_name.starts_with("test_") || file_name.ends_with("_test.py") {
        "pytest".to_string()
    } else {
        "script".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn explicit_venv_dir_resolves_bin_python_and_sets_venv_dir() {
        let dir = env::temp_dir().join(format!("rewindpy-venv-test-{}", std::process::id()));
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let py = bin.join("python");
        fs::write(&py, "#!/bin/sh\n").unwrap();

        let (exe, venv_dir) = discover_python_executable(
            None,
            Some(&dir),
            &dir,
            &RewindPyToolConfig::default(),
        )
        .unwrap();
        assert_eq!(exe, py);
        assert_eq!(venv_dir.as_deref(), Some(dir.as_path()));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_explicit_venv_returns_clear_error() {
        let missing = env::temp_dir().join("rewindpy-nonexistent-venv-999999");
        let err = discover_python_executable(
            None,
            Some(&missing),
            Path::new("."),
            &RewindPyToolConfig::default(),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("virtualenv path does not exist"),
            "unexpected error: {err}"
        );
    }
}
