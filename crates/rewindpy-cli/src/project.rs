use anyhow::{bail, Context, Result};
use clap::ValueEnum;
use serde::Deserialize;
use std::env;
use std::ffi::OsString;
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
    project: Option<PyProjectMeta>,
    tool: Option<PyProjectTool>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct PyProjectMeta {
    name: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct PyProjectTool {
    rewindpy: Option<RewindPyToolConfig>,
    uv: Option<UvToolConfig>,
    hatch: Option<HatchToolConfig>,
    pdm: Option<toml::Value>,
    poetry: Option<PoetryToolMeta>,
    setuptools: Option<SetuptoolsToolConfig>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct UvToolConfig {
    workspace: Option<UvWorkspaceConfig>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct UvWorkspaceConfig {
    members: Option<Vec<String>>,
    exclude: Option<Vec<String>>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct HatchToolConfig {
    envs: Option<toml::Value>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct PoetryToolMeta {
    name: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct SetuptoolsToolConfig {
    packages: Option<SetuptoolsPackagesConfig>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct SetuptoolsPackagesConfig {
    find: Option<SetuptoolsFindConfig>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct SetuptoolsFindConfig {
    #[serde(rename = "where")]
    where_dirs: Option<StringOrVec>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
enum StringOrVec {
    One(String),
    Many(Vec<String>),
}

impl StringOrVec {
    fn into_vec(self) -> Vec<String> {
        match self {
            StringOrVec::One(s) => vec![s],
            StringOrVec::Many(v) => v,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
struct PoetryToml {
    virtualenvs: Option<PoetryVirtualenvsConfig>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct PoetryVirtualenvsConfig {
    path: Option<String>,
}

#[derive(Clone, Debug)]
pub struct DiscoveredPyProject {
    pub project_root: PathBuf,
    pub package_root: PathBuf,
    pub workspace_root: PathBuf,
    pub tool_config: RewindPyToolConfig,
    pub python_exe: PathBuf,
    pub venv_dir: Option<PathBuf>,
    pub venv_source: Option<String>,
    pub has_rewindpy: bool,
    pub python_version: String,
    pub pythonpath_entries: Vec<PathBuf>,
    pub workspace_input_roots: Vec<PathBuf>,
}

/// Split a pytest nodeid on `::` ONLY when bracket nesting depth (`[` / `]`) is 0.
pub fn split_nodeid_outside_brackets(target: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    let bytes = target.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'[' => {
                depth += 1;
                i += 1;
            }
            b']' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b':' if depth == 0 && bytes.get(i + 1) == Some(&b':') => {
                parts.push(&target[start..i]);
                i += 2;
                start = i;
            }
            _ => {
                i += 1;
            }
        }
    }
    parts.push(&target[start..]);
    parts
}

fn file_part(target: &str) -> &str {
    split_nodeid_outside_brackets(target)
        .into_iter()
        .next()
        .unwrap_or(target)
}

fn parse_pyproject_toml(pyproject_path: &Path) -> PyProjectToml {
    let Ok(text) = fs::read_to_string(pyproject_path) else {
        return PyProjectToml::default();
    };
    toml::from_str(&text).unwrap_or_default()
}

fn is_package_root(dir: &Path) -> bool {
    dir.join("pyproject.toml").is_file()
        || dir.join("setup.py").is_file()
        || dir.join("setup.cfg").is_file()
        || dir.join("manage.py").is_file()
        || dir.join("Pipfile").is_file()
}

fn has_explicit_workspace_marker(dir: &Path) -> bool {
    if dir.join("uv.lock").is_file()
        || dir.join("poetry.lock").is_file()
        || dir.join("pdm.lock").is_file()
        || dir.join("pixi.toml").is_file()
        || dir.join("pixi.lock").is_file()
        || dir.join("Pipfile.lock").is_file()
    {
        return true;
    }
    let pyproject = dir.join("pyproject.toml");
    if pyproject.is_file() {
        let parsed = parse_pyproject_toml(&pyproject);
        if let Some(tool) = parsed.tool {
            if tool.uv.and_then(|u| u.workspace).is_some()
                || tool.hatch.and_then(|h| h.envs).is_some()
                || tool.pdm.is_some()
            {
                return true;
            }
        }
    }
    false
}

fn has_task_runner_workspace_marker(dir: &Path) -> bool {
    dir.join("tox.ini").is_file() || dir.join("noxfile.py").is_file()
}

fn is_pytest_config_root(dir: &Path) -> bool {
    dir.join("pytest.ini").is_file()
        || dir.join(".pytest.ini").is_file()
        || dir.join("pytest.toml").is_file()
        || dir.join(".pytest.toml").is_file()
        || dir.join("tox.ini").is_file()
}

fn walk_up_for_pytest_config_root(start: &Path) -> Option<PathBuf> {
    let mut cur = Some(start);
    while let Some(dir) = cur {
        if is_pytest_config_root(dir) {
            return Some(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    None
}

fn walk_up_for_package_root(start: &Path) -> Option<PathBuf> {
    let mut cur = Some(start);
    while let Some(dir) = cur {
        if is_package_root(dir) {
            return Some(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    None
}

fn resolve_search_start(start_dir: &Path, target_hint: Option<&str>) -> PathBuf {
    let Some(hint) = target_hint else {
        return start_dir.to_path_buf();
    };
    let trimmed = hint.trim();
    if trimmed.is_empty() {
        return start_dir.to_path_buf();
    }
    let fp = file_part(trimmed);
    let candidate_str = if Path::new(fp).exists() || start_dir.join(fp).exists() {
        fp.to_string()
    } else {
        let tokens = split_cli_tokens(trimmed);
        let tok = extract_target_token(&tokens)
            .or_else(|| tokens.first().map(String::as_str))
            .unwrap_or(fp);
        file_part(tok).to_string()
    };
    let p = Path::new(&candidate_str);
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        start_dir.join(p)
    };
    if abs.is_file() {
        abs.parent().unwrap_or(start_dir).to_path_buf()
    } else if abs.is_dir() {
        abs
    } else {
        start_dir.to_path_buf()
    }
}

/// Resolve both `(package_root, workspace_root)` for single-package and monorepo layouts.
pub fn resolve_monorepo_roots(start_dir: &Path, target_hint: Option<&str>) -> (PathBuf, PathBuf) {
    let search_start = resolve_search_start(start_dir, target_hint);
    let package_root = walk_up_for_package_root(&search_start)
        .or_else(|| walk_up_for_package_root(start_dir))
        .or_else(|| walk_up_for_pytest_config_root(&search_start))
        .or_else(|| walk_up_for_pytest_config_root(start_dir))
        .unwrap_or_else(|| start_dir.to_path_buf());

    let mut task_runner_root: Option<PathBuf> = None;
    let mut git_root: Option<PathBuf> = None;

    for dir in package_root.ancestors() {
        if has_explicit_workspace_marker(dir) {
            let ws = dir.to_path_buf();
            return (package_root, ws);
        }
        if task_runner_root.is_none() && has_task_runner_workspace_marker(dir) {
            task_runner_root = Some(dir.to_path_buf());
        }
        if dir.join(".git").exists() {
            git_root = Some(dir.to_path_buf());
            break;
        }
    }

    let workspace_root = if let Some(ref tr) = task_runner_root {
        if *tr != package_root || git_root.is_none() {
            tr.clone()
        } else {
            git_root.unwrap_or_else(|| package_root.clone())
        }
    } else {
        git_root.unwrap_or_else(|| package_root.clone())
    };

    (package_root, workspace_root)
}

pub fn find_project_root(start_dir: &Path, target_hint: Option<&str>) -> PathBuf {
    resolve_monorepo_roots(start_dir, target_hint).0
}

pub fn load_tool_config(pyproject_path: &Path) -> RewindPyToolConfig {
    parse_pyproject_toml(pyproject_path)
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

    find_python_src_in(&roots, installed_rewind_home().as_deref())
}

/// `$REWIND_HOME` (non-empty), else `$HOME/.rewind`: where `install.sh` puts `python/src`.
fn installed_rewind_home() -> Option<PathBuf> {
    let non_empty = |key: &str| {
        env::var_os(key)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    non_empty("REWIND_HOME").or_else(|| non_empty("HOME").map(|h| h.join(".rewind")))
}

/// Source checkouts above any of `roots` win; otherwise the installed runtime under
/// `<rewind_home>/python/src` (an installed binary in `~/.local/bin` has no such ancestor).
fn find_python_src_in(roots: &[PathBuf], rewind_home: Option<&Path>) -> Option<PathBuf> {
    let has_runtime = |src: &Path| src.join("rewindpy").join("worker.py").is_file();
    for start in roots {
        let mut cur = Some(start.as_path());
        while let Some(dir) = cur {
            let candidate = dir.join("python").join("src");
            if has_runtime(&candidate) {
                return Some(candidate);
            }
            cur = dir.parent();
        }
    }
    rewind_home
        .map(|home| home.join("python").join("src"))
        .filter(|src| has_runtime(src))
}

pub fn infer_venv_dir_from_python(python_exe: &Path) -> Option<PathBuf> {
    let bin_dir = python_exe.parent()?;
    let bin_name = bin_dir.file_name().and_then(|s| s.to_str())?;
    if bin_name != "bin" && !bin_name.eq_ignore_ascii_case("scripts") {
        return None;
    }
    let parent = bin_dir.parent()?;
    if parent.join("pyvenv.cfg").is_file() || parent.join("conda-meta").is_dir() {
        return Some(parent.to_path_buf());
    }
    if matches!(
        parent.to_str(),
        Some("" | "/" | "/usr" | "/usr/local" | "/opt/homebrew" | "/opt/local")
    ) {
        return None;
    }
    let parent_name = parent.file_name().and_then(|s| s.to_str())?;
    if parent_name.to_ascii_lowercase().contains("venv") || parent_name.starts_with('.') {
        return Some(parent.to_path_buf());
    }
    None
}

fn lexical_normalize_path(path: PathBuf) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    let mut has_root = false;
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => {
                out.push(comp.as_os_str());
                has_root = true;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                let can_pop = matches!(out.components().next_back(), Some(Component::Normal(_)));
                if can_pop {
                    out.pop();
                } else if !has_root {
                    out.push("..");
                }
            }
            Component::Normal(s) => out.push(s),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

fn lexical_absolutize(path: &Path) -> Result<PathBuf> {
    if !path.is_relative() {
        return Ok(path.to_path_buf());
    }
    let cwd = env::current_dir().context("failed to determine current working directory")?;
    Ok(lexical_normalize_path(cwd.join(path)))
}

/// Resolve CWD-relative Python target path tokens to absolute paths when the caller invoked
/// `rewindpy` from a directory different from `project_root` and the target does not exist
/// relative to `project_root` (preserving in-project relative targets and nodeids verbatim).
pub fn resolve_target_tokens_for_project(
    project_root: &Path,
    cwd: &Path,
    tokens: &[String],
) -> Vec<String> {
    if cwd == project_root || tokens.is_empty() {
        return tokens.to_vec();
    }
    let mut out = Vec::with_capacity(tokens.len());
    let mut skip_next = false;
    let mut skip_launcher_checked = false;
    for tok in tokens {
        let trimmed = tok.trim();
        if trimmed.is_empty() {
            out.push(tok.clone());
            continue;
        }
        if skip_next {
            skip_next = false;
            out.push(tok.clone());
            continue;
        }
        if !skip_launcher_checked {
            skip_launcher_checked = true;
            if is_python_launcher_token(trimmed) {
                out.push(tok.clone());
                continue;
            }
        }
        if trimmed == "--" {
            out.push(tok.clone());
            continue;
        }
        if trimmed.starts_with('-') {
            if !trimmed.contains('=') && flag_takes_separate_value(trimmed) {
                skip_next = true;
            }
            out.push(tok.clone());
            continue;
        }
        let parts = split_nodeid_outside_brackets(trimmed);
        let fp = parts.first().copied().unwrap_or(trimmed);
        let p = Path::new(fp);
        if p.is_relative() && !project_root.join(p).exists() {
            let from_cwd = cwd.join(p);
            if from_cwd.exists() {
                let abs = lexical_normalize_path(from_cwd);
                let mut rebuilt = abs.to_string_lossy().into_owned();
                for suffix in &parts[1..] {
                    rebuilt.push_str("::");
                    rebuilt.push_str(suffix);
                }
                out.push(rebuilt);
                continue;
            }
        }
        out.push(tok.clone());
    }
    out
}

fn resolve_venv_python(venv_path: &Path) -> Result<(PathBuf, Option<PathBuf>)> {
    if !venv_path.exists() {
        bail!("virtualenv path does not exist: {}", venv_path.display());
    }
    // Absolutize lexically without `fs::canonicalize`: Python inspects `argv[0]`
    // to locate `pyvenv.cfg` next to the venv's `bin/python` symlink.
    let abs_venv = lexical_absolutize(venv_path)?;
    if abs_venv.is_file() {
        let inferred_venv = abs_venv.parent().and_then(|bin_dir| {
            let name = bin_dir.file_name().and_then(|s| s.to_str())?;
            if name == "bin" || name.eq_ignore_ascii_case("scripts") {
                bin_dir.parent().map(Path::to_path_buf)
            } else {
                None
            }
        });
        return Ok((abs_venv, inferred_venv));
    }
    if abs_venv.is_dir() {
        for rel in [
            "bin/python",
            "bin/python3",
            "Scripts/python.exe",
            "python.exe",
        ] {
            let cand = abs_venv.join(rel);
            if cand.is_file() {
                return Ok((cand, Some(abs_venv)));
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

fn sorted_child_dirs(parent: &Path) -> Vec<PathBuf> {
    let Ok(read_dir) = fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = read_dir
        .filter_map(|res| res.ok())
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    dirs.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    dirs
}

fn check_tool_cfg_for_root(
    root: &Path,
    tool_cfg: &RewindPyToolConfig,
) -> Option<(PathBuf, Option<PathBuf>, Option<String>)> {
    if let Some(ref cfg_py) = tool_cfg.python {
        let p = PathBuf::from(cfg_py);
        let resolved = if p.is_relative() { root.join(p) } else { p };
        if resolved.exists() {
            let inferred_venv = resolve_venv_python(&resolved).ok().and_then(|(_, v)| v);
            return Some((
                resolved,
                inferred_venv,
                Some("tool.rewindpy.python".to_string()),
            ));
        }
    }
    if let Some(ref cfg_venv) = tool_cfg.venv {
        let p = PathBuf::from(cfg_venv);
        let resolved = if p.is_relative() { root.join(p) } else { p };
        if resolved.exists() {
            if let Ok((exe, venv_dir)) = resolve_venv_python(&resolved) {
                return Some((exe, venv_dir, Some("tool.rewindpy.venv".to_string())));
            }
        }
    }
    None
}

fn discover_local_venv_in_dir(dir: &Path) -> Option<(PathBuf, Option<PathBuf>, Option<String>)> {
    for name in [".venv", "venv"] {
        if let Ok((exe, venv_dir)) = resolve_venv_python(&dir.join(name)) {
            return Some((exe, venv_dir, Some("venv".to_string())));
        }
    }

    let pdm_file = dir.join(".pdm-python");
    if pdm_file.is_file() {
        if let Ok(text) = fs::read_to_string(&pdm_file) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                let raw = PathBuf::from(trimmed);
                let resolved = if raw.is_relative() {
                    dir.join(raw)
                } else {
                    raw
                };
                if let Ok((exe, venv_dir)) = resolve_venv_python(&resolved) {
                    return Some((exe, venv_dir, Some("pdm".to_string())));
                }
            }
        }
    }

    let pixi_envs = dir.join(".pixi").join("envs");
    if pixi_envs.is_dir() {
        let default_env = pixi_envs.join("default");
        if let Ok((exe, venv_dir)) = resolve_venv_python(&default_env) {
            return Some((exe, venv_dir, Some("pixi".to_string())));
        }
        for env_dir in sorted_child_dirs(&pixi_envs) {
            if env_dir.file_name().and_then(|s| s.to_str()) == Some("default") {
                continue;
            }
            if let Ok((exe, venv_dir)) = resolve_venv_python(&env_dir) {
                return Some((exe, venv_dir, Some("pixi".to_string())));
            }
        }
    }

    let tox_dir = dir.join(".tox");
    if tox_dir.is_dir() {
        let mut tox_envs = sorted_child_dirs(&tox_dir);
        tox_envs.sort_by_key(|p| {
            let name = p
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let priority = if name.starts_with("py3") {
                0u8
            } else if name == "py" {
                1u8
            } else {
                2u8
            };
            (priority, name)
        });
        for env_dir in tox_envs {
            if let Ok((exe, venv_dir)) = resolve_venv_python(&env_dir) {
                return Some((exe, venv_dir, Some("tox".to_string())));
            }
        }
    }

    let nox_dir = dir.join(".nox");
    if nox_dir.is_dir() {
        for env_dir in sorted_child_dirs(&nox_dir) {
            if let Ok((exe, venv_dir)) = resolve_venv_python(&env_dir) {
                return Some((exe, venv_dir, Some("nox".to_string())));
            }
        }
    }

    None
}

fn sanitize_slug(name: &str, sep: char) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '.' || ch == '-' || ch == '_' {
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(sep);
        }
    }
    out
}

fn collect_project_names(package_root: &Path, workspace_root: &Path) -> Vec<String> {
    let mut names = Vec::new();
    let mut push_name = |s: &str| {
        let trimmed = s.trim();
        if !trimmed.is_empty() && !names.iter().any(|existing| existing == trimmed) {
            names.push(trimmed.to_string());
        }
    };

    for root in [package_root, workspace_root] {
        let pyproject = root.join("pyproject.toml");
        if pyproject.is_file() {
            let parsed = parse_pyproject_toml(&pyproject);
            if let Some(ref meta) = parsed.project {
                if let Some(ref name) = meta.name {
                    push_name(name);
                }
            }
            if let Some(ref tool) = parsed.tool {
                if let Some(ref poetry) = tool.poetry {
                    if let Some(ref name) = poetry.name {
                        push_name(name);
                    }
                }
            }
        }
        if let Some(dir_name) = root.file_name().and_then(|s| s.to_str()) {
            push_name(dir_name);
        }
    }
    names
}

fn discover_poetry_venv<F>(
    package_root: &Path,
    workspace_root: &Path,
    env_get: &F,
) -> Option<(PathBuf, Option<PathBuf>, Option<String>)>
where
    F: Fn(&str) -> Option<OsString>,
{
    let mut cache_dirs = Vec::new();
    for root in [package_root, workspace_root] {
        let poetry_toml = root.join("poetry.toml");
        if poetry_toml.is_file() {
            if let Ok(text) = fs::read_to_string(&poetry_toml) {
                if let Ok(cfg) = toml::from_str::<PoetryToml>(&text) {
                    if let Some(path_str) = cfg.virtualenvs.and_then(|v| v.path) {
                        let raw = PathBuf::from(path_str.trim());
                        let resolved = if raw.is_relative() {
                            root.join(raw)
                        } else {
                            raw
                        };
                        push_unique(&mut cache_dirs, resolved);
                    }
                }
            }
        }
    }
    if let Some(env_path) = env_get("POETRY_VIRTUALENVS_PATH") {
        let p = PathBuf::from(&env_path);
        if p.is_dir() {
            push_unique(&mut cache_dirs, p);
        } else {
            for part in env::split_paths(&env_path) {
                push_unique(&mut cache_dirs, part);
            }
        }
    }

    if cache_dirs.is_empty() {
        return None;
    }

    let names = collect_project_names(package_root, workspace_root);
    let mut prefixes = Vec::new();
    for name in &names {
        for sep in ['-', '_'] {
            let slug = sanitize_slug(name, sep);
            let hyphenated = slug.replace('_', "-");
            for cand in [slug, hyphenated] {
                if !cand.is_empty() && !prefixes.iter().any(|p| p == &cand) {
                    prefixes.push(cand);
                }
            }
        }
    }

    for cache_dir in cache_dirs {
        if !cache_dir.is_dir() {
            continue;
        }
        let child_dirs = sorted_child_dirs(&cache_dir);
        for prefix in &prefixes {
            let dash_prefix = format!("{prefix}-");
            for entry in &child_dirs {
                let entry_name = entry
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if entry_name.starts_with(&dash_prefix) {
                    if let Ok((exe, venv_dir)) = resolve_venv_python(entry) {
                        return Some((exe, venv_dir, Some("poetry".to_string())));
                    }
                }
            }
        }
    }
    None
}

fn discover_hatch_venv<F>(
    package_root: &Path,
    workspace_root: &Path,
    env_get: &F,
) -> Option<(PathBuf, Option<PathBuf>, Option<String>)>
where
    F: Fn(&str) -> Option<OsString>,
{
    let mut hatch_bases: Vec<(PathBuf, bool)> = Vec::new();
    if let Some(p) = env_get("HATCH_ENV_TYPE_VIRTUAL_PATH") {
        let path = PathBuf::from(p);
        if !path.as_os_str().is_empty() {
            hatch_bases.push((path, true));
        }
    }
    if let Some(p) = env_get("HATCH_DATA_DIR_VIRTUAL") {
        let path = PathBuf::from(p);
        if !path.as_os_str().is_empty() {
            hatch_bases.push((path, false));
        }
    }
    if hatch_bases.is_empty() {
        return None;
    }

    let mut project_names = collect_project_names(package_root, workspace_root);
    let extra: Vec<String> = project_names
        .iter()
        .map(|n| sanitize_slug(n, '-'))
        .collect();
    for slug in extra {
        if !project_names.iter().any(|existing| existing == &slug) {
            project_names.push(slug);
        }
    }

    for (base, allow_direct_default) in hatch_bases {
        if !base.is_dir() {
            continue;
        }
        for name in &project_names {
            let proj_dir = base.join(name);
            if proj_dir.is_dir() {
                if let Ok((exe, venv_dir)) = resolve_venv_python(&proj_dir) {
                    return Some((exe, venv_dir, Some("hatch".to_string())));
                }
                if let Ok((exe, venv_dir)) = resolve_venv_python(&proj_dir.join("default")) {
                    return Some((exe, venv_dir, Some("hatch".to_string())));
                }
                for sub in sorted_child_dirs(&proj_dir) {
                    if let Ok((exe, venv_dir)) = resolve_venv_python(&sub) {
                        return Some((exe, venv_dir, Some("hatch".to_string())));
                    }
                    if let Ok((exe, venv_dir)) = resolve_venv_python(&sub.join("default")) {
                        return Some((exe, venv_dir, Some("hatch".to_string())));
                    }
                    for leaf in sorted_child_dirs(&sub) {
                        if let Ok((exe, venv_dir)) = resolve_venv_python(&leaf) {
                            return Some((exe, venv_dir, Some("hatch".to_string())));
                        }
                    }
                }
            }

            let dash_prefix = format!("{name}-").to_ascii_lowercase();
            for entry in sorted_child_dirs(&base) {
                let entry_name = entry
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if entry_name.starts_with(&dash_prefix) {
                    if let Ok((exe, venv_dir)) = resolve_venv_python(&entry) {
                        return Some((exe, venv_dir, Some("hatch".to_string())));
                    }
                }
            }
        }
        if allow_direct_default {
            if let Ok((exe, venv_dir)) = resolve_venv_python(&base.join("default")) {
                return Some((exe, venv_dir, Some("hatch".to_string())));
            }
        }
    }
    None
}

fn discover_pipenv_venv<F>(
    package_root: &Path,
    workspace_root: &Path,
    env_get: &F,
) -> Option<(PathBuf, Option<PathBuf>, Option<String>)>
where
    F: Fn(&str) -> Option<OsString>,
{
    let workon_raw = env_get("WORKON_HOME")?;
    let workon_dir = PathBuf::from(workon_raw);
    if !workon_dir.is_dir() {
        return None;
    }

    let mut prefixes = Vec::new();
    for root in [package_root, workspace_root] {
        if let Some(dir_name) = root.file_name().and_then(|s| s.to_str()) {
            let exact = format!("{dir_name}-");
            if !prefixes.iter().any(|p| p == &exact) {
                prefixes.push(exact);
            }
            let sanitized = format!("{}-", sanitize_slug(dir_name, '-'));
            if !prefixes.iter().any(|p| p == &sanitized) {
                prefixes.push(sanitized);
            }
        }
    }

    let child_dirs = sorted_child_dirs(&workon_dir);
    for prefix in prefixes {
        let lower_prefix = prefix.to_ascii_lowercase();
        for entry in &child_dirs {
            let name = entry.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if name.starts_with(&prefix) || name.to_ascii_lowercase().starts_with(&lower_prefix) {
                if let Ok((exe, venv_dir)) = resolve_venv_python(entry) {
                    return Some((exe, venv_dir, Some("pipenv".to_string())));
                }
            }
        }
    }
    None
}

fn find_on_path_with_env<F>(bin: &str, env_get: &F) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<OsString>,
{
    let path_var = env_get("PATH")?;
    for dir in env::split_paths(&path_var) {
        let cand = dir.join(bin);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

fn discover_python_with_env<F>(
    cli_python: Option<&Path>,
    cli_venv: Option<&Path>,
    package_root: &Path,
    workspace_root: &Path,
    tool_cfg: &RewindPyToolConfig,
    env_get: F,
) -> Result<(PathBuf, Option<PathBuf>, Option<String>)>
where
    F: Fn(&str) -> Option<OsString>,
{
    if let Some(p) = cli_python {
        let venv = cli_venv
            .map(Path::to_path_buf)
            .or_else(|| infer_venv_dir_from_python(p));
        return Ok((p.to_path_buf(), venv, Some("cli-python".to_string())));
    }
    if let Some(venv) = cli_venv {
        let (exe, venv_dir) = resolve_venv_python(venv)?;
        return Ok((exe, venv_dir, Some("cli-venv".to_string())));
    }
    if let Some(env_venv) = env_get("REWIND_VENV") {
        let trimmed = env_venv.to_string_lossy();
        if !trimmed.trim().is_empty() {
            let path = if trimmed.trim() == trimmed.as_ref() {
                PathBuf::from(&env_venv)
            } else {
                PathBuf::from(trimmed.trim())
            };
            let (exe, venv_dir) = resolve_venv_python(&path)?;
            return Ok((exe, venv_dir, Some("REWIND_VENV".to_string())));
        }
    }

    if let Some(found) = check_tool_cfg_for_root(package_root, tool_cfg) {
        return Ok(found);
    }
    if workspace_root != package_root {
        let ws_pyproject = workspace_root.join("pyproject.toml");
        if ws_pyproject.is_file() {
            let ws_cfg = load_tool_config(&ws_pyproject);
            if let Some(found) = check_tool_cfg_for_root(workspace_root, &ws_cfg) {
                return Ok(found);
            }
        }
    }

    if package_root.ancestors().any(|a| a == workspace_root) {
        for dir in package_root.ancestors() {
            if let Some(found) = discover_local_venv_in_dir(dir) {
                return Ok(found);
            }
            if dir == workspace_root {
                break;
            }
        }
    } else {
        for dir in [package_root, workspace_root] {
            if let Some(found) = discover_local_venv_in_dir(dir) {
                return Ok(found);
            }
        }
    }

    if let Some(found) = discover_poetry_venv(package_root, workspace_root, &env_get) {
        return Ok(found);
    }
    if let Some(found) = discover_hatch_venv(package_root, workspace_root, &env_get) {
        return Ok(found);
    }
    if let Some(found) = discover_pipenv_venv(package_root, workspace_root, &env_get) {
        return Ok(found);
    }

    for key in ["VIRTUAL_ENV", "CONDA_PREFIX"] {
        if let Some(path) = env_get(key) {
            if !path.is_empty() {
                if let Ok((exe, venv_dir)) = resolve_venv_python(Path::new(&path)) {
                    return Ok((exe, venv_dir, Some(key.to_string())));
                }
            }
        }
    }

    for name in ["python3", "python"] {
        if let Some(found) = find_on_path_with_env(name, &env_get) {
            return Ok((found, None, Some("PATH".to_string())));
        }
    }

    bail!(
        "could not locate a Python interpreter (checked --python, --venv, REWIND_VENV, pyproject.toml, .venv, venv, .pdm-python, .pixi, .tox, .nox, Poetry/Hatch/Pipenv caches, VIRTUAL_ENV, CONDA_PREFIX, PATH)"
    )
}

pub fn discover_python_executable_with_workspace(
    cli_python: Option<&Path>,
    cli_venv: Option<&Path>,
    package_root: &Path,
    workspace_root: &Path,
    tool_cfg: &RewindPyToolConfig,
) -> Result<(PathBuf, Option<PathBuf>, Option<String>)> {
    discover_python_with_env(
        cli_python,
        cli_venv,
        package_root,
        workspace_root,
        tool_cfg,
        |key| env::var_os(key),
    )
}

pub fn discover_python_executable(
    cli_python: Option<&Path>,
    cli_venv: Option<&Path>,
    project_root: &Path,
    tool_cfg: &RewindPyToolConfig,
) -> Result<(PathBuf, Option<PathBuf>)> {
    let (_, workspace_root) = resolve_monorepo_roots(project_root, None);
    let (exe, venv_dir, _) = discover_python_executable_with_workspace(
        cli_python,
        cli_venv,
        project_root,
        &workspace_root,
        tool_cfg,
    )?;
    Ok((exe, venv_dir))
}

fn push_unique(entries: &mut Vec<PathBuf>, candidate: PathBuf) {
    if !entries.iter().any(|existing| existing == &candidate) {
        entries.push(candidate);
    }
}

fn is_ignored_python_dir(dir: &Path) -> bool {
    let name = dir.file_name().and_then(|s| s.to_str()).unwrap_or("");
    name.starts_with('.')
        || name == "__pycache__"
        || name == "venv"
        || name == "node_modules"
        || rewind_core::hash::should_skip_python_target_dir(dir)
        || name == "dist"
        || name == "build"
        || name.ends_with(".egg-info")
}

fn dir_contains_py_or_subpackage(dir: &Path, max_depth: usize) -> bool {
    if max_depth == 0 {
        return false;
    }
    let Ok(read_dir) = fs::read_dir(dir) else {
        return false;
    };
    let mut subdirs = Vec::new();
    for entry in read_dir.filter_map(|r| r.ok()) {
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if path.is_file() {
            if name_str.ends_with(".py") {
                return true;
            }
        } else if path.is_dir() && !is_ignored_python_dir(&path) {
            subdirs.push(path);
        }
    }
    subdirs
        .into_iter()
        .any(|sub| dir_contains_py_or_subpackage(&sub, max_depth - 1))
}

fn has_pep420_namespace_package(root: &Path) -> bool {
    for sub in sorted_child_dirs(root) {
        if is_ignored_python_dir(&sub) {
            continue;
        }
        if !sub.join("__init__.py").is_file() && dir_contains_py_or_subpackage(&sub, 3) {
            return true;
        }
    }
    false
}

fn has_python_package_or_namespace(root: &Path) -> bool {
    for sub in sorted_child_dirs(root) {
        if is_ignored_python_dir(&sub) {
            continue;
        }
        if sub.join("__init__.py").is_file() || dir_contains_py_or_subpackage(&sub, 3) {
            return true;
        }
    }
    false
}

fn glob_segment_matches(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn glob_path_matches(rel_parts: &[&str], pat_parts: &[&str]) -> bool {
    if pat_parts.is_empty() {
        return rel_parts.is_empty();
    }
    if pat_parts[0] == "**" {
        return glob_path_matches(rel_parts, &pat_parts[1..])
            || (!rel_parts.is_empty() && glob_path_matches(&rel_parts[1..], pat_parts));
    }
    if rel_parts.is_empty() {
        return false;
    }
    glob_segment_matches(pat_parts[0], rel_parts[0])
        && glob_path_matches(&rel_parts[1..], &pat_parts[1..])
}

fn expand_workspace_glob_step(cur: &Path, segments: &[&str], out: &mut Vec<PathBuf>) {
    if segments.is_empty() {
        if cur.is_dir() {
            push_unique(out, cur.to_path_buf());
        }
        return;
    }
    let seg = segments[0];
    let rest = &segments[1..];
    if seg == "**" {
        expand_workspace_glob_step(cur, rest, out);
        for sub in sorted_child_dirs(cur) {
            if is_ignored_python_dir(&sub) {
                continue;
            }
            expand_workspace_glob_step(&sub, segments, out);
        }
    } else if seg.contains(['*', '?']) {
        for sub in sorted_child_dirs(cur) {
            let name = sub.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if is_ignored_python_dir(&sub) {
                continue;
            }
            if glob_segment_matches(seg, name) {
                expand_workspace_glob_step(&sub, rest, out);
            }
        }
    } else {
        let next = cur.join(seg);
        if next.is_dir() {
            expand_workspace_glob_step(&next, rest, out);
        }
    }
}

fn expand_workspace_members(
    base: &Path,
    members: &[String],
    excludes: &[String],
) -> Vec<PathBuf> {
    let mut matched = Vec::new();
    for pattern in members {
        let segments: Vec<&str> = pattern
            .split('/')
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != ".")
            .collect();
        expand_workspace_glob_step(base, &segments, &mut matched);
    }

    if excludes.is_empty() {
        return matched;
    }

    let exclude_patterns: Vec<Vec<&str>> = excludes
        .iter()
        .map(|p| {
            p.split('/')
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != ".")
                .collect()
        })
        .collect();

    matched
        .into_iter()
        .filter(|dir| {
            let Ok(rel) = dir.strip_prefix(base) else {
                return true;
            };
            let rel_parts: Vec<String> = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect();
            let rel_refs: Vec<&str> = rel_parts.iter().map(String::as_str).collect();
            !exclude_patterns
                .iter()
                .any(|pat| glob_path_matches(&rel_refs, pat))
        })
        .collect()
}

fn extract_toml_pythonpath_entries(val: Option<&toml::Value>) -> Vec<String> {
    match val {
        Some(toml::Value::String(s)) => split_cli_tokens(s),
        Some(toml::Value::Array(items)) => items
            .iter()
            .filter_map(|v| match v {
                toml::Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn strip_ini_comment(line: &str) -> &str {
    let mut quote: Option<char> = None;
    let mut prev_ws = true;
    let mut chars = line.char_indices();
    while let Some((idx, ch)) = chars.next() {
        match quote {
            Some(q) => {
                if ch == '\\' && q == '"' {
                    chars.next();
                } else if ch == q {
                    quote = None;
                }
            }
            None => {
                if ch == '\'' || ch == '"' {
                    quote = Some(ch);
                } else if prev_ws && (ch == '#' || ch == ';') {
                    return &line[..idx];
                }
            }
        }
        prev_ws = ch.is_whitespace();
    }
    line
}

fn parse_ini_section_pythonpath(text: &str, target_section: &str) -> Vec<String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut in_section = false;
    let mut collecting = false;
    let mut raw_value = String::new();

    for raw_line in text.lines() {
        let trimmed_start = raw_line.trim_start();
        if trimmed_start.is_empty()
            || trimmed_start.starts_with('#')
            || trimmed_start.starts_with(';')
        {
            continue;
        }
        if raw_line.starts_with([' ', '\t']) {
            if in_section && collecting {
                let cleaned = strip_ini_comment(trimmed_start).trim();
                if !cleaned.is_empty() {
                    if !raw_value.is_empty() {
                        raw_value.push(' ');
                    }
                    raw_value.push_str(cleaned);
                }
            }
            continue;
        }
        collecting = false;
        if let Some(after_open) = trimmed_start.strip_prefix('[') {
            in_section = after_open
                .find(']')
                .is_some_and(|close_idx| after_open[..close_idx].trim() == target_section);
            continue;
        }
        if in_section {
            if let Some(sep_idx) = raw_line.find(['=', ':']) {
                let key = raw_line[..sep_idx].trim();
                if key == "pythonpath" {
                    collecting = true;
                    raw_value.clear();
                    let val = strip_ini_comment(&raw_line[sep_idx + 1..]).trim();
                    if !val.is_empty() {
                        raw_value.push_str(val);
                    }
                }
            }
        }
    }

    if raw_value.is_empty() {
        Vec::new()
    } else {
        split_cli_tokens(&raw_value)
    }
}

fn collect_pytest_pythonpath_roots(root: &Path, workspace_roots: &mut Vec<PathBuf>) {
    let mut raw_entries: Vec<String> = Vec::new();

    let pyproject = root.join("pyproject.toml");
    if pyproject.is_file() {
        if let Ok(text) = fs::read_to_string(&pyproject) {
            if let Ok(doc) = toml::from_str::<toml::Value>(&text) {
                if let Some(pytest_tbl) = doc.get("tool").and_then(|t| t.get("pytest")) {
                    raw_entries.extend(extract_toml_pythonpath_entries(
                        pytest_tbl.get("ini_options").and_then(|o| o.get("pythonpath")),
                    ));
                    raw_entries.extend(extract_toml_pythonpath_entries(
                        pytest_tbl.get("pythonpath"),
                    ));
                }
            }
        }
    }

    for toml_name in ["pytest.toml", ".pytest.toml"] {
        let path = root.join(toml_name);
        if path.is_file() {
            if let Ok(text) = fs::read_to_string(&path) {
                if let Ok(doc) = toml::from_str::<toml::Value>(&text) {
                    raw_entries.extend(extract_toml_pythonpath_entries(
                        doc.get("pytest").and_then(|p| p.get("pythonpath")),
                    ));
                }
            }
        }
    }

    for (ini_name, section) in [
        ("pytest.ini", "pytest"),
        (".pytest.ini", "pytest"),
        ("tox.ini", "pytest"),
        ("setup.cfg", "tool:pytest"),
    ] {
        let path = root.join(ini_name);
        if path.is_file() {
            if let Ok(text) = fs::read_to_string(&path) {
                raw_entries.extend(parse_ini_section_pythonpath(&text, section));
            }
        }
    }

    for raw in raw_entries {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let p = Path::new(trimmed);
        let cand = lexical_normalize_path(if p.is_absolute() {
            p.to_path_buf()
        } else {
            root.join(p)
        });
        if cand.is_dir() {
            push_unique(workspace_roots, cand);
        }
    }
}

/// Derive `PYTHONPATH` entries for single-package, `src/`, PEP 420 namespace, and uv/setuptools monorepo layouts.
pub fn derive_pythonpath_entries(package_root: &Path, workspace_root: &Path) -> Vec<PathBuf> {
    derive_pythonpath_and_workspace_roots(package_root, workspace_root).0
}

fn derive_pythonpath_and_workspace_roots(
    package_root: &Path,
    workspace_root: &Path,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut entries = Vec::new();
    let mut workspace_roots = Vec::new();
    push_unique(&mut entries, package_root.to_path_buf());

    let pkg_src = package_root.join("src");
    if pkg_src.is_dir() {
        push_unique(&mut entries, pkg_src.clone());
    }

    if workspace_root != package_root {
        push_unique(&mut entries, workspace_root.to_path_buf());
        push_unique(&mut workspace_roots, workspace_root.to_path_buf());
        let ws_src = workspace_root.join("src");
        if ws_src.is_dir() {
            push_unique(&mut entries, ws_src.clone());
            push_unique(&mut workspace_roots, ws_src);
        }
    }

    let mut pyproject_roots = vec![workspace_root];
    if package_root != workspace_root {
        pyproject_roots.push(package_root);
    }

    for root in pyproject_roots {
        collect_pytest_pythonpath_roots(root, &mut workspace_roots);

        let pyproject = root.join("pyproject.toml");
        if !pyproject.is_file() {
            continue;
        }
        let parsed = parse_pyproject_toml(&pyproject);
        let Some(tool) = parsed.tool else {
            continue;
        };

        if let Some(where_dirs) = tool
            .setuptools
            .and_then(|s| s.packages)
            .and_then(|p| p.find)
            .and_then(|f| f.where_dirs)
        {
            for rel in where_dirs.into_vec() {
                let cand = root.join(rel.trim());
                if cand.is_dir() {
                    push_unique(&mut entries, cand.clone());
                    push_unique(&mut workspace_roots, cand);
                }
            }
        }

        if let Some(ws) = tool.uv.and_then(|u| u.workspace) {
            let members = ws.members.unwrap_or_default();
            let excludes = ws.exclude.unwrap_or_default();
            for member_dir in expand_workspace_members(root, &members, &excludes) {
                push_unique(&mut workspace_roots, member_dir.clone());
                let member_src = member_dir.join("src");
                if member_src.is_dir() {
                    push_unique(&mut entries, member_src.clone());
                    push_unique(&mut workspace_roots, member_src);
                } else if has_python_package_or_namespace(&member_dir) {
                    push_unique(&mut entries, member_dir);
                }
            }
        }
    }

    for ns_candidate_root in [package_root.to_path_buf(), pkg_src] {
        if ns_candidate_root.is_dir() && has_pep420_namespace_package(&ns_candidate_root) {
            push_unique(&mut entries, ns_candidate_root);
        }
    }

    (entries, workspace_roots)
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

fn merge_tool_config(pkg: RewindPyToolConfig, ws: RewindPyToolConfig) -> RewindPyToolConfig {
    RewindPyToolConfig {
        python: pkg.python,
        venv: pkg.venv,
        runner: pkg.runner.or(ws.runner),
        preempt_on: pkg.preempt_on.or(ws.preempt_on),
        target: pkg.target.or(ws.target),
    }
}

pub use rewind_core::hash::ExternalScriptImportDir;

/// Resolve the effective external `script.parent()` import directory prepended to `sys.path`
/// by `rewindpy.worker` for non-module, non-directory `script` targets when it is not already
/// covered by `project_root`'s Python directory walk.
pub fn resolve_external_script_import_dir(
    project_root: &Path,
    target: &str,
    target_kind: &str,
) -> ExternalScriptImportDir {
    rewind_core::hash::resolve_external_python_script_import_dir(
        project_root,
        target,
        Some(target_kind),
    )
}

pub fn discover_project_in(
    start_dir: &Path,
    cli_python: Option<&Path>,
    cli_venv: Option<&Path>,
    target_hint: Option<&str>,
) -> Result<DiscoveredPyProject> {
    discover_project_in_with_runner(start_dir, cli_python, cli_venv, target_hint, RunnerMode::Auto)
}

pub fn discover_project_in_with_runner(
    start_dir: &Path,
    cli_python: Option<&Path>,
    cli_venv: Option<&Path>,
    target_hint: Option<&str>,
    runner_mode: RunnerMode,
) -> Result<DiscoveredPyProject> {
    let (package_root, workspace_root) = resolve_monorepo_roots(start_dir, target_hint);
    let pkg_pyproject = package_root.join("pyproject.toml");
    let pkg_cfg = if pkg_pyproject.is_file() {
        load_tool_config(&pkg_pyproject)
    } else {
        RewindPyToolConfig::default()
    };
    let tool_config = if workspace_root != package_root {
        let ws_pyproject = workspace_root.join("pyproject.toml");
        if ws_pyproject.is_file() {
            merge_tool_config(pkg_cfg, load_tool_config(&ws_pyproject))
        } else {
            pkg_cfg
        }
    } else {
        pkg_cfg
    };

    let (python_exe, venv_dir, venv_source) = discover_python_executable_with_workspace(
        cli_python,
        cli_venv,
        &package_root,
        &workspace_root,
        &tool_config,
    )?;
    let (python_version, has_rewindpy) = query_python_version_and_rewindpy(&python_exe)?;

    let (mut pythonpath_entries, mut workspace_input_roots) =
        derive_pythonpath_and_workspace_roots(&package_root, &workspace_root);
    if !has_rewindpy {
        if let Some(repo_py_src) = find_repo_python_src(&package_root) {
            push_unique(&mut pythonpath_entries, repo_py_src);
        }
    }

    if let Some(raw_hint) = target_hint.or(tool_config.target.as_deref()) {
        let trimmed = raw_hint.trim();
        if !trimmed.is_empty() {
            let direct_part = file_part(trimmed);
            let effective_target = if package_root.join(direct_part).exists() {
                trimmed.to_string()
            } else if start_dir != package_root && start_dir.join(direct_part).exists() {
                let resolved = resolve_target_tokens_for_project(
                    &package_root,
                    start_dir,
                    &[trimmed.to_string()],
                );
                resolved.into_iter().next().unwrap_or_else(|| trimmed.to_string())
            } else {
                let raw_tokens = split_cli_tokens(trimmed);
                let resolved_tokens =
                    resolve_target_tokens_for_project(&package_root, start_dir, &raw_tokens);
                resolved_tokens.join(" ")
            };
            let kind =
                classify_target_kind(runner_mode, &tool_config, &package_root, &effective_target);
            if let ExternalScriptImportDir::Dir(script_dir) =
                resolve_external_script_import_dir(&package_root, &effective_target, &kind)
            {
                push_unique(&mut workspace_input_roots, script_dir);
            }
        }
    }

    Ok(DiscoveredPyProject {
        project_root: package_root.clone(),
        package_root,
        workspace_root,
        tool_config,
        python_exe,
        venv_dir,
        venv_source,
        has_rewindpy,
        python_version,
        pythonpath_entries,
        workspace_input_roots,
    })
}

pub fn discover_project(
    cli_python: Option<&Path>,
    cli_venv: Option<&Path>,
    target_hint: Option<&str>,
) -> Result<DiscoveredPyProject> {
    let cwd = env::current_dir().context("failed to determine current working directory")?;
    discover_project_in(&cwd, cli_python, cli_venv, target_hint)
}

fn unquote_cli_token(token: &str) -> &str {
    if token.len() >= 2 {
        let bytes = token.as_bytes();
        if (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\'')
            || (bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
        {
            return &token[1..token.len() - 1];
        }
    }
    token
}

fn is_python_launcher_token(token: &str) -> bool {
    let base = Path::new(unquote_cli_token(token))
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let lower = base.to_ascii_lowercase();
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    if stem == "python" || stem == "python3" {
        return true;
    }
    if let Some(suffix) = stem.strip_prefix("python") {
        return !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    }
    false
}

fn classify_module_name(module: &str) -> String {
    let module = unquote_cli_token(module);
    if module == "pytest" || module.starts_with("pytest.") {
        "pytest".to_string()
    } else if module == "unittest" || module.starts_with("unittest.") {
        "unittest".to_string()
    } else {
        "script".to_string()
    }
}

fn split_cli_tokens(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        match quote {
            Some('\'') => {
                if c == '\'' {
                    quote = None;
                } else {
                    current.push(c);
                }
                in_token = true;
            }
            Some('"') => {
                if c == '"' {
                    quote = None;
                } else if c == '\\' {
                    if let Some(next) = chars.next() {
                        current.push(next);
                    }
                } else {
                    current.push(c);
                }
                in_token = true;
            }
            None => {
                if c.is_whitespace() {
                    if in_token {
                        tokens.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                } else if c == '\'' || c == '"' {
                    quote = Some(c);
                    in_token = true;
                } else if c == '\\' {
                    if let Some(next) = chars.next() {
                        current.push(next);
                    }
                    in_token = true;
                } else {
                    current.push(c);
                    in_token = true;
                }
            }
            _ => unreachable!(),
        }
    }
    if in_token {
        tokens.push(current);
    }
    tokens
}

fn flag_takes_separate_value(flag: &str) -> bool {
    matches!(
        flag,
        "-k" | "-m"
            | "-c"
            | "-o"
            | "-W"
            | "-p"
            | "-n"
            | "-t"
            | "--rootdir"
            | "--confcutdir"
            | "--maxfail"
            | "--tb"
            | "--junitxml"
            | "--junit-xml"
            | "--capture"
            | "--durations"
            | "--basetemp"
            | "--ignore"
            | "--ignore-glob"
            | "--deselect"
            | "--pattern"
            | "--start-directory"
            | "--top-level-directory"
    )
}

/// Return the primary positional target token from a Python target/argument slice, skipping
/// option flags and their separate values.
pub fn extract_target_token(tokens: &[String]) -> Option<&str> {
    let mut skip_next = false;
    for tok in tokens {
        let trimmed = tok.trim();
        if trimmed.is_empty() {
            continue;
        }
        if skip_next {
            skip_next = false;
            continue;
        }
        if trimmed == "--" {
            continue;
        }
        if trimmed.starts_with('-') {
            if !trimmed.contains('=') && flag_takes_separate_value(trimmed) {
                skip_next = true;
            }
            continue;
        }
        return Some(trimmed);
    }
    None
}

fn classify_single_target_token(project_root: &Path, target: &str) -> String {
    let parts = split_nodeid_outside_brackets(target);
    let path_part = parts.first().copied().unwrap_or(target);
    let candidate = project_root.join(path_part);
    if candidate.is_dir() || parts.len() > 1 {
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

/// Classify the Python runner mode (`"pytest"`, `"unittest"`, or `"script"`) from raw target CLI
/// tokens BEFORE joining extra flags into a single command string.
pub fn classify_target_kind_args(
    runner_mode: RunnerMode,
    tool_cfg: &RewindPyToolConfig,
    project_root: &Path,
    target_args: &[String],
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

    let tokens: &[String] = if target_args.len() >= 2
        && is_python_launcher_token(&target_args[0])
        && unquote_cli_token(&target_args[1]).starts_with("-m")
    {
        &target_args[1..]
    } else {
        target_args
    };

    if tokens.len() >= 2
        && Path::new(unquote_cli_token(&tokens[0]))
            .file_name()
            .and_then(|s| s.to_str())
            == Some("manage.py")
        && unquote_cli_token(&tokens[1]) == "test"
    {
        return "unittest".to_string();
    }

    if let Some(first) = tokens.first().map(|s| unquote_cli_token(s)) {
        if first == "-m" {
            return tokens
                .get(1)
                .map(|m| classify_module_name(m))
                .unwrap_or_else(|| "script".to_string());
        }
        if let Some(module) = first.strip_prefix("-m") {
            if !module.is_empty() {
                return classify_module_name(module);
            }
        }
    }

    let primary = extract_target_token(tokens)
        .or_else(|| tokens.first().map(String::as_str))
        .unwrap_or("");
    classify_single_target_token(project_root, primary)
}

pub fn classify_target_kind(
    runner_mode: RunnerMode,
    tool_cfg: &RewindPyToolConfig,
    project_root: &Path,
    target: &str,
) -> String {
    let trimmed = target.trim();
    if !trimmed.is_empty() {
        let direct_part = split_nodeid_outside_brackets(trimmed)
            .into_iter()
            .next()
            .unwrap_or(trimmed);
        if project_root.join(direct_part).exists() {
            return classify_target_kind_args(
                runner_mode,
                tool_cfg,
                project_root,
                &[trimmed.to_string()],
            );
        }
    }
    let tokens = split_cli_tokens(trimmed);
    classify_target_kind_args(runner_mode, tool_cfg, project_root, &tokens)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::fs;

    fn make_temp_dir(label: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("rewindpy-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_dummy_python(venv_dir: &Path) -> PathBuf {
        let bin = venv_dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let py = bin.join("python");
        fs::write(&py, "#!/bin/sh\n").unwrap();
        py
    }

    #[test]
    fn python_src_falls_back_to_installed_rewind_home() {
        let root = make_temp_dir("installed-src");
        let write_runtime = |src: &Path| {
            fs::create_dir_all(src.join("rewindpy")).unwrap();
            fs::write(src.join("rewindpy/worker.py"), "").unwrap();
        };
        // Installed layout: binary in ~/.local/bin, runtime in ~/.rewind/python/src.
        let project = root.join("work/proj");
        let bin_dir = root.join(".local/bin");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&bin_dir).unwrap();
        let rewind_home = root.join(".rewind");
        let roots = vec![project.clone(), bin_dir.clone()];

        assert_eq!(find_python_src_in(&roots, Some(&rewind_home)), None);
        write_runtime(&rewind_home.join("python/src"));
        assert_eq!(
            find_python_src_in(&roots, Some(&rewind_home)),
            Some(rewind_home.join("python/src"))
        );
        assert_eq!(find_python_src_in(&roots, None), None);

        // A source checkout above the project still takes precedence.
        write_runtime(&root.join("work/python/src"));
        assert_eq!(
            find_python_src_in(&roots, Some(&rewind_home)),
            Some(root.join("work/python/src"))
        );

        let _ = fs::remove_dir_all(&root);
    }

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

    #[test]
    fn split_nodeid_outside_brackets_handles_nested_and_colons() {
        assert_eq!(
            split_nodeid_outside_brackets("tests/test_a.py::TestCls::test_x[a::b]"),
            vec!["tests/test_a.py", "TestCls", "test_x[a::b]"]
        );
        assert_eq!(
            split_nodeid_outside_brackets("tests/test_a.py::test_x[foo[1::2]::bar]"),
            vec!["tests/test_a.py", "test_x[foo[1::2]::bar]"]
        );
        assert_eq!(
            split_nodeid_outside_brackets("tests/test_a.py"),
            vec!["tests/test_a.py"]
        );
        assert_eq!(
            file_part("tests/test_a.py::test_x[a::b]"),
            "tests/test_a.py"
        );
    }

    #[test]
    fn monorepo_roots_and_pythonpath_with_src_members_and_pep420() {
        let outer = make_temp_dir("monorepo-roots");
        fs::create_dir_all(outer.join(".git")).unwrap();

        let ws = outer.join("py-ws");
        let pkg_a = ws.join("packages/pkg_a");
        let ns_pkg = ws.join("packages/ns_pkg");
        let empty_pkg = ws.join("packages/empty_pkg");
        let ignored_pkg = ws.join("packages/ignored");

        fs::create_dir_all(pkg_a.join("src/pkg_a")).unwrap();
        fs::create_dir_all(pkg_a.join("tests")).unwrap();
        fs::create_dir_all(ns_pkg.join("acme/sub")).unwrap();
        fs::create_dir_all(&empty_pkg).unwrap();
        fs::create_dir_all(ignored_pkg.join("src")).unwrap();
        fs::create_dir_all(ws.join("extra_src")).unwrap();

        fs::write(ws.join("uv.lock"), "").unwrap();
        fs::write(
            ws.join("pyproject.toml"),
            r#"
[tool.uv.workspace]
members = ["packages/*"]
exclude = ["packages/ignored"]

[tool.setuptools.packages.find]
where = ["extra_src"]
"#,
        )
        .unwrap();
        fs::write(pkg_a.join("pyproject.toml"), "[project]\nname = \"pkg-a\"\n").unwrap();
        fs::write(pkg_a.join("src/pkg_a/__init__.py"), "").unwrap();
        fs::write(pkg_a.join("tests/test_a.py"), "def test_x(): pass\n").unwrap();
        fs::write(ns_pkg.join("pyproject.toml"), "").unwrap();
        fs::write(ns_pkg.join("acme/sub/mod.py"), "VALUE = 1\n").unwrap();
        fs::write(empty_pkg.join("pyproject.toml"), "").unwrap();
        fs::write(empty_pkg.join("README.md"), "docs only\n").unwrap();
        fs::write(ignored_pkg.join("pyproject.toml"), "").unwrap();

        let (resolved_pkg, resolved_ws) =
            resolve_monorepo_roots(&ws, Some("packages/pkg_a/tests/test_a.py::test_x[a::b]"));
        assert_eq!(resolved_pkg, pkg_a);
        assert_eq!(resolved_ws, ws);

        let entries = derive_pythonpath_entries(&resolved_pkg, &resolved_ws);
        assert_eq!(entries[0], pkg_a);
        assert_eq!(entries[1], pkg_a.join("src"));
        assert!(entries.contains(&ws));
        assert!(entries.contains(&ws.join("extra_src")));
        assert!(entries.contains(&ns_pkg));
        assert!(!entries.contains(&empty_pkg));
        assert!(!entries.contains(&ignored_pkg.join("src")));

        // Verify unique ordering (no duplicates)
        let mut unique = entries.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), entries.len());

        // When no explicit workspace marker exists, `.git` acts as workspace root
        let git_only = outer.join("git-only-pkg");
        fs::create_dir_all(&git_only).unwrap();
        fs::write(git_only.join("pyproject.toml"), "").unwrap();
        let (p2, w2) = resolve_monorepo_roots(&git_only, None);
        assert_eq!(p2, git_only);
        assert_eq!(w2, outer);

        let _ = fs::remove_dir_all(&outer);
    }

    #[test]
    fn multi_tool_venv_discovery_pixi_pdm_tox_nox_and_external_caches() {
        let base = make_temp_dir("multi-venv");
        let empty_env = |_k: &str| -> Option<OsString> { None };
        let cfg = RewindPyToolConfig::default();

        // 1. Pixi (.pixi/envs/default)
        let pixi_proj = base.join("pixi-proj");
        fs::create_dir_all(&pixi_proj).unwrap();
        let pixi_py = write_dummy_python(&pixi_proj.join(".pixi/envs/default"));
        let (exe, venv, src) =
            discover_python_with_env(None, None, &pixi_proj, &pixi_proj, &cfg, empty_env)
                .unwrap();
        assert_eq!(exe, pixi_py);
        assert_eq!(venv, Some(pixi_proj.join(".pixi/envs/default")));
        assert_eq!(src.as_deref(), Some("pixi"));

        // 2. PDM (.pdm-python)
        let pdm_proj = base.join("pdm-proj");
        fs::create_dir_all(&pdm_proj).unwrap();
        let pdm_py = write_dummy_python(&pdm_proj.join(".pdm/venv"));
        fs::write(pdm_proj.join(".pdm-python"), format!("{}\n", pdm_py.display())).unwrap();
        let (exe, venv, src) =
            discover_python_with_env(None, None, &pdm_proj, &pdm_proj, &cfg, empty_env)
                .unwrap();
        assert_eq!(exe, pdm_py);
        assert_eq!(venv, Some(pdm_proj.join(".pdm/venv")));
        assert_eq!(src.as_deref(), Some("pdm"));

        // 3. Tox (.tox/py312 preferred over .tox/lint)
        let tox_proj = base.join("tox-proj");
        fs::create_dir_all(&tox_proj).unwrap();
        let _lint_py = write_dummy_python(&tox_proj.join(".tox/lint"));
        let py312_py = write_dummy_python(&tox_proj.join(".tox/py312"));
        let (exe, venv, src) =
            discover_python_with_env(None, None, &tox_proj, &tox_proj, &cfg, empty_env)
                .unwrap();
        assert_eq!(exe, py312_py);
        assert_eq!(venv, Some(tox_proj.join(".tox/py312")));
        assert_eq!(src.as_deref(), Some("tox"));

        // 4. Nox (.nox/tests)
        let nox_proj = base.join("nox-proj");
        fs::create_dir_all(&nox_proj).unwrap();
        let nox_py = write_dummy_python(&nox_proj.join(".nox/tests"));
        let (exe, venv, src) =
            discover_python_with_env(None, None, &nox_proj, &nox_proj, &cfg, empty_env)
                .unwrap();
        assert_eq!(exe, nox_py);
        assert_eq!(venv, Some(nox_proj.join(".nox/tests")));
        assert_eq!(src.as_deref(), Some("nox"));

        // 5. Poetry external cache (POETRY_VIRTUALENVS_PATH)
        let poetry_proj = base.join("my_poetry_app");
        fs::create_dir_all(&poetry_proj).unwrap();
        let poetry_cache = base.join("poetry-cache");
        let poetry_venv = poetry_cache.join("my_poetry_app-AbCd1234-py3.12");
        let poetry_py = write_dummy_python(&poetry_venv);
        let mut poetry_env = HashMap::new();
        poetry_env.insert(
            "POETRY_VIRTUALENVS_PATH",
            poetry_cache.as_os_str().to_os_string(),
        );
        let (exe, venv, src) = discover_python_with_env(
            None,
            None,
            &poetry_proj,
            &poetry_proj,
            &cfg,
            |k| poetry_env.get(&k).cloned(),
        )
        .unwrap();
        assert_eq!(exe, poetry_py);
        assert_eq!(venv, Some(poetry_venv));
        assert_eq!(src.as_deref(), Some("poetry"));

        // 6. Hatch external cache (HATCH_DATA_DIR_VIRTUAL)
        let hatch_proj = base.join("hatch-app");
        fs::create_dir_all(&hatch_proj).unwrap();
        let hatch_cache = base.join("hatch-cache");
        let hatch_venv = hatch_cache.join("hatch-app/default");
        let hatch_py = write_dummy_python(&hatch_venv);
        let mut hatch_env = HashMap::new();
        hatch_env.insert(
            "HATCH_DATA_DIR_VIRTUAL",
            hatch_cache.as_os_str().to_os_string(),
        );
        let (exe, venv, src) = discover_python_with_env(
            None,
            None,
            &hatch_proj,
            &hatch_proj,
            &cfg,
            |k| hatch_env.get(&k).cloned(),
        )
        .unwrap();
        assert_eq!(exe, hatch_py);
        assert_eq!(venv, Some(hatch_venv));
        assert_eq!(src.as_deref(), Some("hatch"));

        // 7. Pipenv external cache (WORKON_HOME)
        let pipenv_proj = base.join("pipenv-app");
        fs::create_dir_all(&pipenv_proj).unwrap();
        let workon_home = base.join("workon-home");
        let pipenv_venv = workon_home.join("pipenv-app-xYz99");
        let pipenv_py = write_dummy_python(&pipenv_venv);
        let mut pipenv_env = HashMap::new();
        pipenv_env.insert("WORKON_HOME", workon_home.as_os_str().to_os_string());
        let (exe, venv, src) = discover_python_with_env(
            None,
            None,
            &pipenv_proj,
            &pipenv_proj,
            &cfg,
            |k| pipenv_env.get(&k).cloned(),
        )
        .unwrap();
        assert_eq!(exe, pipenv_py);
        assert_eq!(venv, Some(pipenv_venv));
        assert_eq!(src.as_deref(), Some("pipenv"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn classify_manage_py_and_dash_m_targets() {
        let root = make_temp_dir("classify-cli");
        let cfg = RewindPyToolConfig::default();
        let kind = |target| classify_target_kind(RunnerMode::Auto, &cfg, &root, target);

        assert_eq!(kind("manage.py test"), "unittest");
        assert_eq!(kind("manage.py test app.tests"), "unittest");
        assert_eq!(kind("./manage.py test app.tests.TestApi"), "unittest");
        assert_eq!(kind("services/web/manage.py test"), "unittest");
        assert_eq!(kind("manage.py runserver"), "script");

        assert_eq!(kind("-m pytest tests/test_a.py"), "pytest");
        assert_eq!(kind("-mpytest tests/test_a.py"), "pytest");
        assert_eq!(kind("'-m' 'pytest' tests/test_a.py"), "pytest");
        assert_eq!(kind("python -m pytest.__main__ -k foo"), "pytest");
        assert_eq!(kind("-m unittest discover -s tests"), "unittest");
        assert_eq!(kind("-munittest discover -s tests"), "unittest");
        assert_eq!(kind("python3 -m unittest discover -s tests"), "unittest");
        assert_eq!(kind("-m app.run --port 8000"), "script");
        assert_eq!(kind("tests/test_a.py::TestCls::test_x[a::b]"), "pytest");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn infer_venv_dir_from_python_detects_venv_and_ignores_system() {
        let root = make_temp_dir("infer-venv");
        let venv = root.join("custom-env");
        let py = write_dummy_python(&venv);
        // Without pyvenv.cfg or venv/dot name, should not infer
        assert_eq!(infer_venv_dir_from_python(&py), None);
        // With pyvenv.cfg, detects venv
        fs::write(venv.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
        assert_eq!(infer_venv_dir_from_python(&py).as_deref(), Some(venv.as_path()));

        // System prefixes and bare names are ignored
        assert_eq!(infer_venv_dir_from_python(Path::new("/usr/bin/python3")), None);
        assert_eq!(
            infer_venv_dir_from_python(Path::new("/usr/local/bin/python3")),
            None
        );
        assert_eq!(
            infer_venv_dir_from_python(Path::new("/opt/homebrew/bin/python3")),
            None
        );
        assert_eq!(infer_venv_dir_from_python(Path::new("python3")), None);

        // Name containing "venv" or starting with '.' is detected even without pyvenv.cfg
        let dot_venv = root.join(".venv-live");
        let dot_py = write_dummy_python(&dot_venv);
        assert_eq!(
            infer_venv_dir_from_python(&dot_py).as_deref(),
            Some(dot_venv.as_path())
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn discover_python_with_cli_python_infers_venv_dir() {
        let root = make_temp_dir("cli-py-infer");
        let venv = root.join(".venv-live");
        let py = write_dummy_python(&venv);
        fs::write(venv.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();

        let (exe, venv_dir, src) = discover_python_with_env(
            Some(&py),
            None,
            &root,
            &root,
            &RewindPyToolConfig::default(),
            |_| None,
        )
        .unwrap();
        assert_eq!(exe, py);
        assert_eq!(venv_dir.as_deref(), Some(venv.as_path()));
        assert_eq!(src.as_deref(), Some("cli-python"));

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn discover_project_in_uses_provided_start_dir() {
        use std::os::unix::fs::PermissionsExt;

        let root = make_temp_dir("discover-in");
        fs::write(root.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        let venv = root.join(".venv");
        let bin = venv.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let py = bin.join("python");
        fs::write(&py, "#!/bin/sh\necho '3.13.18'\necho '1'\n").unwrap();
        let mut perms = fs::metadata(&py).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&py, perms).unwrap();
        fs::write(venv.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();

        let proj = discover_project_in(&root, None, None, None).unwrap();
        assert_eq!(proj.project_root, root);
        assert_eq!(proj.python_exe, py);
        assert_eq!(proj.venv_dir.as_deref(), Some(venv.as_path()));
        assert_eq!(proj.python_version, "3.13.18");
        assert!(proj.has_rewindpy);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn classify_target_kind_and_args_extracts_target_token_before_joining_flags() {
        let root = make_temp_dir("classify-extra-flags");
        fs::write(root.join("example_test.py"), "def test_smoke():\n    assert True\n").unwrap();
        fs::write(root.join("script.py"), "print('hi')\n").unwrap();
        let cfg = RewindPyToolConfig::default();

        assert_eq!(
            extract_target_token(&["example_test.py".to_string(), "-q".to_string()]).as_deref(),
            Some("example_test.py")
        );
        assert_eq!(
            extract_target_token(&[
                "-q".to_string(),
                "-k".to_string(),
                "test_smoke".to_string(),
                "example_test.py".to_string()
            ])
            .as_deref(),
            Some("example_test.py")
        );

        assert_eq!(
            classify_target_kind(RunnerMode::Auto, &cfg, &root, "example_test.py -q"),
            "pytest"
        );
        assert_eq!(
            classify_target_kind(RunnerMode::Auto, &cfg, &root, "-q example_test.py"),
            "pytest"
        );
        assert_eq!(
            classify_target_kind_args(
                RunnerMode::Auto,
                &cfg,
                &root,
                &["example_test.py".to_string(), "-q".to_string()]
            ),
            "pytest"
        );
        assert_eq!(
            classify_target_kind_args(
                RunnerMode::Auto,
                &cfg,
                &root,
                &["-q".to_string(), "example_test.py".to_string(), "-k".to_string(), "smoke".to_string()]
            ),
            "pytest"
        );
        assert_eq!(
            classify_target_kind_args(
                RunnerMode::Auto,
                &cfg,
                &root,
                &["-q".to_string(), "script.py".to_string()]
            ),
            "script"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn x_rust_05_derives_pytest_pythonpath_workspace_roots_from_pyproject_and_ini_configs() {
        let base = make_temp_dir("x-rust-05-pytest-pythonpath");
        let ext_pyproject_arr = base.join("ext_pyproject_arr");
        let ext_pyproject_str = base.join("ext_pyproject_str");
        let ext_pytest9 = base.join("ext_pytest9");
        let ext_toml = base.join("ext_pytest_toml");
        let ext_dot_toml = base.join("ext_dot_pytest_toml");
        let ext_ini_1 = base.join("ext_ini_1");
        let ext_ini_spaced = base.join("ext ini spaced");
        let ext_dot_ini = base.join("ext_dot_ini");
        let ext_tox = base.join("ext_tox");
        let ext_setup = base.join("ext_setup");
        let ext_ignored = base.join("ext_ignored");
        let pkg = base.join("pkg");
        for d in [
            &ext_pyproject_arr,
            &ext_pyproject_str,
            &ext_pytest9,
            &ext_toml,
            &ext_dot_toml,
            &ext_ini_1,
            &ext_ini_spaced,
            &ext_dot_ini,
            &ext_tox,
            &ext_setup,
            &ext_ignored,
            &pkg,
        ] {
            fs::create_dir_all(d).unwrap();
        }
        let pkg_tox_extra = pkg.join(".tox/extra");
        fs::create_dir_all(&pkg_tox_extra).unwrap();

        fs::write(
            pkg.join("pyproject.toml"),
            r#"
[project]
name = "demo"

[tool.pytest.ini_options]
pythonpath = ["../ext_pyproject_arr", ".tox/extra", "../missing_opt_dir"]

[tool.pytest]
pythonpath = "../ext_pytest9 ../ext_pyproject_str"
"#,
        )
        .unwrap();
        fs::write(
            pkg.join("pytest.toml"),
            "[pytest]\npythonpath = [\"../ext_pytest_toml\"]\n",
        )
        .unwrap();
        fs::write(
            pkg.join(".pytest.toml"),
            "[pytest]\npythonpath = \"../ext_dot_pytest_toml\"\n",
        )
        .unwrap();
        fs::write(
            pkg.join("pytest.ini"),
            r#"
[pytest]
pythonpath =
    ../ext_ini_1  # inline comment
    "../ext ini spaced"
[other]
pythonpath = ../ext_ignored
"#,
        )
        .unwrap();
        fs::write(
            pkg.join(".pytest.ini"),
            "[pytest]\npythonpath = ../ext_dot_ini\n",
        )
        .unwrap();
        fs::write(
            pkg.join("tox.ini"),
            "[pytest]\npythonpath = ../ext_tox\n[testenv]\npythonpath = ../ext_ignored\n",
        )
        .unwrap();
        fs::write(
            pkg.join("setup.cfg"),
            "[metadata]\nname = demo\n[tool:pytest]\npythonpath =\n    ../ext_setup\n",
        )
        .unwrap();

        let (_, ws_roots) = derive_pythonpath_and_workspace_roots(&pkg, &pkg);
        for expected in [
            &ext_pyproject_arr,
            &ext_pyproject_str,
            &ext_pytest9,
            &ext_toml,
            &ext_dot_toml,
            &ext_ini_1,
            &ext_ini_spaced,
            &ext_dot_ini,
            &ext_tox,
            &ext_setup,
            &pkg_tox_extra,
        ] {
            assert!(
                ws_roots.contains(expected),
                "missing expected pytest pythonpath root {} in {ws_roots:?}",
                expected.display()
            );
        }
        assert!(
            !ws_roots.contains(&ext_ignored),
            "non-pytest section pythonpath must be ignored: {ws_roots:?}"
        );
        assert!(
            !ws_roots.contains(&base.join("missing_opt_dir")),
            "non-existent pythonpath entry must not be added: {ws_roots:?}"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn af_rust_04_discovers_external_script_import_dir_without_polluting_pythonpath() {
        use std::os::unix::fs::PermissionsExt;

        let base = make_temp_dir("af-rust-04-script-import");
        let proj = base.join("proj");
        let ext = base.join("outside_scripts");
        fs::create_dir_all(&proj).unwrap();
        fs::create_dir_all(&ext).unwrap();
        fs::write(proj.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        let script = ext.join("run_job.py");
        fs::write(&script, "print('ok')\n").unwrap();

        let fake_py = base.join("python3");
        fs::write(&fake_py, "#!/bin/sh\necho '3.12.0'\necho '1'\n").unwrap();
        let mut perms = fs::metadata(&fake_py).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_py, perms).unwrap();

        let discovered = discover_project_in(
            &proj,
            Some(&fake_py),
            None,
            Some(script.to_str().unwrap()),
        )
        .unwrap();
        let ext_canon = fs::canonicalize(&ext).unwrap();
        assert!(
            discovered.workspace_input_roots.contains(&ext_canon),
            "workspace_input_roots should include external script parent: {:?}",
            discovered.workspace_input_roots
        );
        assert!(
            !discovered.pythonpath_entries.contains(&ext_canon),
            "pythonpath_entries must not pollute PYTHONPATH with script.parent(): {:?}",
            discovered.pythonpath_entries
        );

        let discovered_pytest = discover_project_in_with_runner(
            &proj,
            Some(&fake_py),
            None,
            Some(script.to_str().unwrap()),
            RunnerMode::Pytest,
        )
        .unwrap();
        assert!(
            !discovered_pytest.workspace_input_roots.contains(&ext_canon),
            "RunnerMode::Pytest should not treat script as script import dir"
        );

        let _ = fs::remove_dir_all(&base);
    }
}
