use anyhow::{bail, Context, Result};
use clap::ValueEnum;
use serde::Deserialize;
use std::env;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum RunnerMode {
    Auto,
    Pytest,
    Unittest,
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
    pub has_rewindpy: bool,
    pub python_version: String,
    pub pythonpath_entries: Vec<PathBuf>,
}

pub fn find_project_root(start_dir: &Path, target_hint: Option<&str>) -> PathBuf {
    if let Some(hint) = target_hint {
        let file_part = file_part(hint);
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
    parsed.tool.and_then(|t| t.rewindpy).unwrap_or_default()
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
        bail!("virtualenv path does not exist: {}", venv_path.display());
    }
    if venv_path.is_file() {
        let inferred_venv = venv_path.parent().and_then(|bin_dir| {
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
        for rel in [
            "bin/python",
            "bin/python3",
            "Scripts/python.exe",
            "python.exe",
        ] {
            let cand = venv_path.join(rel);
            if cand.is_file() {
                return Ok((cand, Some(venv_path.to_path_buf())));
            }
        }
        bail!(
            "could not find python executable inside virtualenv {} (checked bin/python, bin/python3, Scripts/python.exe, python.exe)",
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
    for dir in project_root.ancestors() {
        let workspace = dir.join("uv.lock").is_file()
            || fs::read_to_string(dir.join("pyproject.toml"))
                .is_ok_and(|text| text.contains("[tool.uv.workspace]"));
        if dir == project_root || workspace {
            if let Ok(found) = resolve_venv_python(&dir.join(".venv")) {
                return Ok(found);
            }
        }
        if workspace {
            break;
        }
    }
    for key in ["VIRTUAL_ENV", "CONDA_PREFIX"] {
        if let Some(path) = env::var_os(key) {
            if let Ok(found) = resolve_venv_python(Path::new(&path)) {
                return Ok(found);
            }
        }
    }
    for name in ["python3", "python"] {
        if let Some(found) = find_on_path(name) {
            return Ok((found, None));
        }
    }
    bail!(
        "could not locate a Python interpreter (checked --python, --venv, REWIND_VENV, pyproject.toml, .venv, VIRTUAL_ENV, CONDA_PREFIX, PATH)"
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
    if project_root.join("src").is_dir() {
        pythonpath_entries.push(project_root.join("src"));
    }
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
        has_rewindpy,
        python_version,
        pythonpath_entries,
    })
}

fn file_part(target: &str) -> &str {
    let mut depth = 0usize;
    for (i, ch) in target.char_indices() {
        match ch {
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            ':' if depth == 0 && target[i..].starts_with("::") => return &target[..i],
            _ => {}
        }
    }
    target
}

pub fn classify_target_kind(
    runner_mode: RunnerMode,
    tool_cfg: &RewindPyToolConfig,
    project_root: &Path,
    target: &str,
) -> String {
    match runner_mode {
        RunnerMode::Pytest => return "pytest".to_string(),
        RunnerMode::Unittest => return "unittest".into(),
        RunnerMode::Script => return "script".to_string(),
        RunnerMode::Auto => {}
    }

    if let Some(ref cfg_runner) = tool_cfg.runner {
        if matches!(cfg_runner.as_str(), "pytest" | "script" | "unittest") {
            return cfg_runner.clone();
        }
    }

    let path_part = file_part(target);
    let candidate = project_root.join(path_part);
    if candidate.is_dir() || path_part != target {
        return "pytest".into();
    }
    if target.contains('.')
        && !target.contains(['/', '\\'])
        && !target.ends_with(".py")
        && !target.starts_with('-')
        && !target.contains(char::is_whitespace)
        && !candidate.exists()
    {
        return "unittest".into();
    }
    if path_part.ends_with(".py") && candidate.is_file() {
        let mut buf = Vec::new();
        if let Ok(file) = fs::File::open(&candidate) {
            let _ = file.take(16384).read_to_end(&mut buf);
        }
        let header = String::from_utf8_lossy(&buf);
        if !header.contains("@pytest.")
            && (header.contains("unittest.TestCase")
                || header.contains("IsolatedAsyncioTestCase")
                || header.contains("(TestCase)")
                || header
                    .lines()
                    .any(|line| line.contains("from unittest import") && line.contains("TestCase")))
        {
            return "unittest".into();
        }
        if header.contains("def test_")
            || header.contains("import pytest")
            || header.contains("@pytest.")
            || Path::new(path_part)
                .components()
                .any(|c| c.as_os_str() == "tests" || c.as_os_str() == "test")
        {
            return "pytest".into();
        }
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
    fn classify_files_and_workspace() {
        let root = env::temp_dir().join(format!("rewindpy-workspace-{}", std::process::id()));
        let member = root.join("aiosqlite");
        fs::create_dir_all(member.join("tests")).unwrap();
        fs::create_dir_all(member.join("src")).unwrap();
        fs::write(member.join("pyproject.toml"), "").unwrap();
        fs::write(root.join("uv.lock"), "").unwrap();
        fs::create_dir_all(root.join(".venv/bin")).unwrap();
        let py = root.join(".venv/bin/python");
        fs::write(&py, "").unwrap();
        let cfg = RewindPyToolConfig::default();
        assert_eq!(
            discover_python_executable(None, None, &member, &cfg)
                .unwrap()
                .0,
            py
        );
        let project = discover_project(Some(Path::new("python3")), None, member.to_str()).unwrap();
        assert_eq!(project.pythonpath_entries[1], member.join("src"));
        let kind = |target| classify_target_kind(RunnerMode::Auto, &cfg, &member, target);
        for base in ["TestCase", "IsolatedAsyncioTestCase"] {
            fs::write(
                member.join("tests/smoke.py"),
                format!("class Smoke(unittest.{base}): pass"),
            )
            .unwrap();
            assert_eq!(kind("tests/smoke.py"), "unittest");
        }
        fs::write(member.join("tests/helper_checks.py"), "def test_a(): pass").unwrap();
        fs::write(member.join("main.py"), "print(1)").unwrap();
        assert_eq!(kind("tests/helper_checks.py"), "pytest");
        assert_eq!(kind("main.py"), "script");
        assert_eq!(kind("pkg.mod.TestCls.test_m"), "unittest");
        assert_eq!(kind("tests/smoke.py::test_x[a::b]"), "pytest");
        assert_eq!(
            classify_target_kind(RunnerMode::Unittest, &cfg, &member, "main.py"),
            "unittest"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn conda_discovery() {
        // Isolate environment overrides from concurrently running tests.
        if let Ok(root) = env::var("REWIND_TEST_CONDA_ROOT") {
            let py = discover_python_executable(None, None, Path::new(&root), &Default::default())
                .unwrap()
                .0;
            assert_eq!(py, Path::new(&root).join("python.exe"));
            return;
        }
        let root = env::temp_dir().join(format!("rewindpy-conda-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("python.exe"), "").unwrap();
        let status = Command::new(env::current_exe().unwrap())
            .arg("conda_discovery")
            .env_remove("REWIND_VENV")
            .env_remove("VIRTUAL_ENV")
            .env("CONDA_PREFIX", &root)
            .env("REWIND_TEST_CONDA_ROOT", &root)
            .status()
            .unwrap();
        fs::remove_dir_all(root).unwrap();
        assert!(status.success());
    }

    #[test]
    fn explicit_venv_dir_resolves_bin_python_and_sets_venv_dir() {
        let dir = env::temp_dir().join(format!("rewindpy-venv-test-{}", std::process::id()));
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let py = bin.join("python");
        fs::write(&py, "#!/bin/sh\n").unwrap();

        let (exe, venv_dir) =
            discover_python_executable(None, Some(&dir), &dir, &RewindPyToolConfig::default())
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
