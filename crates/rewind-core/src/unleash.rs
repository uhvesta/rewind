//! Zero-Config Autonomous Flake Hunter (`rewind unleash`) Core Engine.
//!
//! Implements the 4-phase autonomous flake hunting pipeline:
//! - Phase 0 (`DiscoveryManifest`): Zero-config multi-ecosystem project discovery.
//! - Phase 1 (`RiskVector` & Tier-2.5 Bipartite `Pure(t)` Pruner): Static risk profiling and
//!   writer->reader pollution graph pruning that preserves order-pollution victims.
//! - Phase 2 (`ThompsonBanditAllocator`): Deterministic cost-normalized Thompson Sampling
//!   backed by [`SplitMix64`].
//! - Phase 3 (`QuarantineGate` & `rewind-proof/v1` Ranked Report): 6-gate zero-false-positive
//!   quarantine evaluation (the last gate checks every claim against stored runs) and ranked
//!   proof report generation.
//!
//! Execution lives in [`hunt`] (probe loop over a [`hunt::ProbeExecutor`]) and test-class
//! enumeration / risk profiling from class files in [`bytecode`].

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path};
use walkdir::WalkDir;

use crate::capsule_v2::FlakeAxis;
use crate::prng::SplitMix64;
use crate::schema::{classify_outcome, OutcomeBreakdown, OutcomeClass};
use crate::store::RunStore;

pub mod bytecode;
#[cfg(test)]
mod fixtures;
pub mod hunt;

use self::hunt::FlakeCategory;

// ---------------------------------------------------------------------------
// Phase 0: DiscoveryManifest
// ---------------------------------------------------------------------------

/// Supported build systems and test runners discovered by Phase 0.
#[derive(
    Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum BuildSystemKind {
    #[default]
    Gradle,
    Maven,
    Bazel,
    PythonUv,
    PythonPoetry,
    PythonPytest,
    PythonUnittest,
}

/// A single test suite / module / target discovered in a repository.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredTestSuite {
    pub id: String,
    pub build_system: BuildSystemKind,
    pub module_path: String,
    pub task_or_target: String,
    pub runtime: String,
}

/// Zero-config repository discovery output produced by Phase 0.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveryManifest {
    pub repo_root: String,
    pub build_systems: Vec<BuildSystemKind>,
    pub suites: Vec<DiscoveredTestSuite>,
    pub jdk_homes: Vec<String>,
    pub python_venvs: Vec<String>,
    pub port_isolation_default: bool,
}

const ALWAYS_IGNORED_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    ".gradle",
    ".venv",
    "venv",
    ".tox",
    ".jdks",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    "bazel-bin",
    "bazel-out",
    "bazel-testlogs",
];

fn normalize_rel_path(rel: &Path) -> String {
    let s = rel.to_string_lossy().replace('\\', "/");
    if s.is_empty() {
        ".".to_string()
    } else {
        s
    }
}

fn rel_has_ancestor_component(rel: &Path, target: &str) -> bool {
    let mut comps: Vec<_> = rel.components().collect();
    if !comps.is_empty() {
        comps.pop();
    }
    comps
        .into_iter()
        .any(|c| matches!(c, Component::Normal(os) if os == target))
}

fn should_descend_dir(repo_root: &Path, dir_path: &Path) -> bool {
    if dir_path == repo_root {
        return true;
    }
    let Some(name) = dir_path.file_name().and_then(|n| n.to_str()) else {
        return true;
    };
    if ALWAYS_IGNORED_DIRS.contains(&name) {
        return false;
    }
    if name == "build" {
        let rel = dir_path.strip_prefix(repo_root).unwrap_or(dir_path);
        // Always skip root-level `build` output directory.
        if rel == Path::new("build") {
            return false;
        }
        // Skip Gradle module output `sub/build` only when not under a `src/...` source tree
        // and the parent actually looks like a Gradle module.
        if !rel_has_ancestor_component(rel, "src")
            && dir_path.parent().is_some_and(|p| {
                p.join("build.gradle").is_file() || p.join("build.gradle.kts").is_file()
            })
        {
            return false;
        }
    }
    true
}

fn detect_gradle_task_suffix(content: &str) -> &'static str {
    let is_android = content.contains("com.android.application")
        || content.contains("com.android.library")
        || content.contains("com.android.test")
        || content.contains("com.android.dynamic-feature")
        || content.contains("libs.plugins.android");
    if is_android {
        return "testDebugUnitTest";
    }

    let is_kmp = content.contains("kotlin(\"multiplatform\")")
        || content.contains("kotlin('multiplatform')")
        || content.contains("org.jetbrains.kotlin.multiplatform")
        || content.contains("kotlin.multiplatform");
    if is_kmp {
        return "jvmTest";
    }

    "test"
}

fn parse_gradle_includes(content: &str) -> Vec<String> {
    let mut modules = Vec::new();
    let bytes = content.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        // Skip line comments `//`
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Check for standalone `include` keyword (not `includeBuild`)
        if bytes[i..].starts_with(b"include") {
            let prev_ok = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            let after = i + "include".len();
            let next_ok =
                after < len && (bytes[after] == b'(' || bytes[after].is_ascii_whitespace());
            if prev_ok && next_ok {
                let mut j = after;
                while j < len && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                let paren_mode = j < len && bytes[j] == b'(';
                if paren_mode {
                    j += 1;
                }
                while j < len {
                    let b = bytes[j];
                    if paren_mode && b == b')' {
                        j += 1;
                        break;
                    }
                    if !paren_mode && (b == b'\n' || b == b';') {
                        break;
                    }
                    if b == b'"' || b == b'\'' {
                        let quote = b;
                        j += 1;
                        let start = j;
                        while j < len && bytes[j] != quote {
                            j += 1;
                        }
                        if j > start {
                            modules.push(content[start..j].to_string());
                        }
                        if j < len {
                            j += 1;
                        }
                    } else {
                        j += 1;
                    }
                }
                i = j;
                continue;
            }
        }
        i += 1;
    }

    modules
}

fn parse_bazel_test_targets(content: &str) -> Vec<(String, &'static str)> {
    let mut targets = Vec::new();
    let bytes = content.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    let rules: &[(&str, &str)] = &[
        ("java_test", "jvm"),
        ("kt_jvm_test", "jvm"),
        ("py_test", "python"),
    ];

    while i < len {
        // Skip Bazel `#` comments
        if bytes[i] == b'#' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Skip top-level string literals
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            let q = bytes[i];
            i += 1;
            while i < len && bytes[i] != q {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if i < len {
                i += 1;
            }
            continue;
        }

        let mut matched_rule: Option<(&str, &str)> = None;
        for &(rule, runtime) in rules {
            if bytes[i..].starts_with(rule.as_bytes()) {
                let prev_ok =
                    i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
                let after = i + rule.len();
                if prev_ok {
                    let mut k = after;
                    while k < len && bytes[k].is_ascii_whitespace() {
                        k += 1;
                    }
                    if k < len && bytes[k] == b'(' {
                        matched_rule = Some((rule, runtime));
                        i = k + 1;
                        break;
                    }
                }
            }
        }

        if let Some((_rule, runtime)) = matched_rule {
            let block_start = i;
            let mut depth: usize = 1;
            while i < len && depth > 0 {
                let b = bytes[i];
                if b == b'#' {
                    while i < len && bytes[i] != b'\n' {
                        i += 1;
                    }
                    continue;
                }
                if b == b'"' || b == b'\'' {
                    let q = b;
                    i += 1;
                    while i < len && bytes[i] != q {
                        if bytes[i] == b'\\' && i + 1 < len {
                            i += 2;
                        } else {
                            i += 1;
                        }
                    }
                    if i < len {
                        i += 1;
                    }
                    continue;
                }
                if b == b'(' {
                    depth += 1;
                } else if b == b')' {
                    depth -= 1;
                }
                i += 1;
            }
            let block_end = if depth == 0 { i - 1 } else { i };
            let block = &content[block_start..block_end];
            if let Some(name) = extract_bazel_name_attr(block) {
                targets.push((name, runtime));
            }
            continue;
        }

        i += 1;
    }

    targets
}

fn extract_bazel_name_attr(block: &str) -> Option<String> {
    let bytes = block.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        if bytes[i] == b'#' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            let q = bytes[i];
            i += 1;
            while i < len && bytes[i] != q {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if i < len {
                i += 1;
            }
            continue;
        }
        if bytes[i..].starts_with(b"name") {
            let prev_ok = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            let mut j = i + 4;
            let after_ok = j < len && !(bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_');
            if prev_ok && after_ok {
                while j < len && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < len && bytes[j] == b'=' {
                    j += 1;
                    while j < len && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < len && (bytes[j] == b'"' || bytes[j] == b'\'') {
                        let q = bytes[j];
                        j += 1;
                        let start = j;
                        while j < len && bytes[j] != q {
                            j += 1;
                        }
                        if j > start {
                            return Some(block[start..j].to_string());
                        }
                    }
                }
            }
        }
        i += 1;
    }

    None
}

fn is_valid_python_venv(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    dir.join("pyvenv.cfg").is_file()
        || dir.join("bin").join("python").exists()
        || dir.join("bin").join("python3").exists()
        || dir.join("Scripts").join("python.exe").exists()
}

fn is_valid_jdk_home(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    dir.join("bin").join("java").exists()
        || dir.join("bin").join("java.exe").exists()
        || dir.join("release").is_file()
}

fn discover_python_venvs(repo_root: &Path) -> BTreeSet<String> {
    let mut venvs = BTreeSet::new();

    for candidate in [".venv", "venv"] {
        let p = repo_root.join(candidate);
        if is_valid_python_venv(&p) {
            venvs.insert(p.to_string_lossy().into_owned());
        }
    }

    let tox_dir = repo_root.join(".tox");
    if tox_dir.is_dir() {
        if let Ok(entries) = fs::read_dir(&tox_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.join("bin").join("python").exists() || p.join("bin").join("python3").exists() {
                    venvs.insert(p.to_string_lossy().into_owned());
                }
            }
        }
    }

    if let Ok(val) = std::env::var("VIRTUAL_ENV") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            let p = Path::new(trimmed);
            if is_valid_python_venv(p) {
                venvs.insert(p.to_string_lossy().into_owned());
            }
        }
    }

    venvs
}

fn discover_jdk_homes(repo_root: &Path) -> BTreeSet<String> {
    let mut jdks = BTreeSet::new();

    if let Ok(val) = std::env::var("JAVA_HOME") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            let p = Path::new(trimmed);
            if is_valid_jdk_home(p) {
                jdks.insert(p.to_string_lossy().into_owned());
            }
        }
    }

    let jdks_dir = repo_root.join(".jdks");
    if jdks_dir.is_dir() {
        if let Ok(entries) = fs::read_dir(&jdks_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if is_valid_jdk_home(&p) {
                    jdks.insert(p.to_string_lossy().into_owned());
                } else {
                    let mac_home = p.join("Contents").join("Home");
                    if is_valid_jdk_home(&mac_home) {
                        jdks.insert(mac_home.to_string_lossy().into_owned());
                    }
                }
            }
        }
    }

    jdks
}

fn is_python_test_filename(name: &str) -> bool {
    name.ends_with(".py") && (name.starts_with("test_") || name.ends_with("_test.py"))
}

/// Phase 0: Zero-config multi-ecosystem project discovery.
///
/// Discovers Gradle, Maven, Bazel, and Python (`uv`, `poetry`, `pytest`, `unittest`)
/// test suites, JDK homes, and Python virtual environments without recursing into
/// `.git`, `node_modules`, `target`, `.gradle`, or root-level `build` directories.
pub fn discover_project(repo_root: &Path) -> Result<DiscoveryManifest> {
    if !repo_root.exists() || !repo_root.is_dir() {
        bail!(
            "repository root does not exist or is not a directory: {}",
            repo_root.display()
        );
    }

    let mut build_systems = BTreeSet::new();
    let mut suites_map: BTreeMap<(BuildSystemKind, String), DiscoveredTestSuite> = BTreeMap::new();

    // Track per-ecosystem discovered files for deterministic post-walk assembly.
    let mut gradle_files: BTreeMap<String, String> = BTreeMap::new();
    let mut gradle_settings_includes: BTreeSet<String> = BTreeSet::new();
    let mut pom_files: BTreeMap<String, String> = BTreeMap::new();
    let mut bazel_build_files: BTreeMap<String, String> = BTreeMap::new();
    let mut has_bazel_root = false;

    let mut has_uv = false;
    let mut has_poetry = false;
    let mut has_pytest = false;
    let mut has_unittest_signal = false;
    let mut python_test_files: BTreeSet<String> = BTreeSet::new();
    let mut python_tests_dirs: BTreeSet<String> = BTreeSet::new();

    for entry in WalkDir::new(repo_root)
        .follow_links(false)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            if e.file_type().is_dir() {
                should_descend_dir(repo_root, e.path())
            } else {
                true
            }
        })
    {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        let path = entry.path();
        if entry.depth() == 0 {
            continue;
        }
        let rel = path.strip_prefix(repo_root).unwrap_or(path);
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };

        if entry.file_type().is_dir() {
            if name == "tests" {
                python_tests_dirs.insert(normalize_rel_path(rel));
            }
            continue;
        }

        if !entry.file_type().is_file() {
            continue;
        }

        let parent_rel = rel.parent().map(normalize_rel_path).unwrap_or_else(|| ".".to_string());

        match name {
            "settings.gradle" | "settings.gradle.kts" => {
                build_systems.insert(BuildSystemKind::Gradle);
                if let Ok(content) = fs::read_to_string(path) {
                    for inc in parse_gradle_includes(&content) {
                        gradle_settings_includes.insert(inc);
                    }
                }
            }
            "build.gradle" | "build.gradle.kts" => {
                build_systems.insert(BuildSystemKind::Gradle);
                let content = fs::read_to_string(path).unwrap_or_default();
                gradle_files.entry(parent_rel).or_insert(content);
            }
            "pom.xml" => {
                build_systems.insert(BuildSystemKind::Maven);
                let content = fs::read_to_string(path).unwrap_or_default();
                pom_files.entry(parent_rel).or_insert(content);
            }
            "MODULE.bazel" | "WORKSPACE" | "WORKSPACE.bazel" => {
                build_systems.insert(BuildSystemKind::Bazel);
                has_bazel_root = true;
            }
            "BUILD.bazel" | "BUILD" => {
                build_systems.insert(BuildSystemKind::Bazel);
                let content = fs::read_to_string(path).unwrap_or_default();
                bazel_build_files.insert(parent_rel, content);
            }
            "uv.lock" => {
                has_uv = true;
            }
            "poetry.lock" => {
                has_poetry = true;
            }
            "pytest.ini" | "conftest.py" => {
                has_pytest = true;
            }
            "pyproject.toml" => {
                if let Ok(content) = fs::read_to_string(path) {
                    if content.contains("[tool.uv]") {
                        has_uv = true;
                    }
                    if content.contains("[tool.poetry]") {
                        has_poetry = true;
                    }
                    if content.contains("[tool.pytest") || content.contains("pytest") {
                        has_pytest = true;
                    }
                    if content.contains("[build-system]") || content.contains("[project]") {
                        has_unittest_signal = true;
                    }
                }
            }
            "setup.cfg" => {
                if let Ok(content) = fs::read_to_string(path) {
                    if content.contains("[tool:pytest]") {
                        has_pytest = true;
                    }
                }
            }
            _ if is_python_test_filename(name)
                || (name.ends_with(".py")
                    && name != "__init__.py"
                    && rel.components().any(|c| c.as_os_str() == "tests")) =>
            {
                let rel_str = normalize_rel_path(rel);
                if let Ok(content) = fs::read_to_string(path) {
                    if content.contains("unittest.TestCase")
                        || content.contains("IsolatedAsyncioTestCase")
                        || content.contains("unittest.main")
                    {
                        has_unittest_signal = true;
                        python_test_files.insert(rel_str);
                    } else if is_python_test_filename(name) || content.contains("def test_") {
                        python_test_files.insert(rel_str);
                    }
                } else if is_python_test_filename(name) {
                    python_test_files.insert(rel_str);
                }
            }
            _ => {}
        }
    }

    // 1. Assemble Gradle suites
    if build_systems.contains(&BuildSystemKind::Gradle) {
        for inc in &gradle_settings_includes {
            let trimmed = inc.trim_start_matches(':');
            if trimmed.is_empty() {
                continue;
            }
            let rel_mod = trimmed.replace(':', "/");
            if repo_root.join(&rel_mod).is_dir() && !gradle_files.contains_key(&rel_mod) {
                gradle_files.insert(rel_mod, String::new());
            }
        }

        let has_subprojects = gradle_files.keys().any(|k| k != ".");
        let root_has_tests = repo_root.join("src").join("test").is_dir()
            || repo_root.join("src").join("jvmTest").is_dir()
            || repo_root.join("src").join("commonTest").is_dir()
            || repo_root.join("src").join("androidTest").is_dir();

        for (module_path, content) in &gradle_files {
            if module_path == "." && has_subprojects && !root_has_tests {
                continue;
            }
            let suffix = detect_gradle_task_suffix(content);
            let task = if module_path == "." {
                suffix.to_string()
            } else {
                let gradle_path = format!(":{}", module_path.replace('/', ":"));
                format!("{gradle_path}:{suffix}")
            };
            let id = format!("gradle:{}", task.trim_start_matches(':'));
            suites_map.insert(
                (BuildSystemKind::Gradle, id.clone()),
                DiscoveredTestSuite {
                    id,
                    build_system: BuildSystemKind::Gradle,
                    module_path: module_path.clone(),
                    task_or_target: task,
                    runtime: "jvm".to_string(),
                },
            );
        }
    }

    // 2. Assemble Maven suites
    if build_systems.contains(&BuildSystemKind::Maven) {
        let has_submodules = pom_files.keys().any(|k| k != ".");
        for (module_path, content) in &pom_files {
            let is_aggregator =
                content.contains("<packaging>pom</packaging>") && content.contains("<modules>");
            let mod_dir = if module_path == "." {
                repo_root.to_path_buf()
            } else {
                repo_root.join(module_path)
            };
            let has_tests = mod_dir.join("src").join("test").is_dir();
            if is_aggregator && has_submodules && !has_tests {
                continue;
            }
            let (id, task) = if module_path == "." {
                ("maven:test".to_string(), "test".to_string())
            } else {
                (
                    format!("maven:{module_path}:test"),
                    format!("-pl {module_path} test"),
                )
            };
            suites_map.insert(
                (BuildSystemKind::Maven, id.clone()),
                DiscoveredTestSuite {
                    id,
                    build_system: BuildSystemKind::Maven,
                    module_path: module_path.clone(),
                    task_or_target: task,
                    runtime: "jvm".to_string(),
                },
            );
        }
    }

    // 3. Assemble Bazel suites
    if build_systems.contains(&BuildSystemKind::Bazel) || has_bazel_root {
        for (pkg_path, content) in &bazel_build_files {
            for (target_name, runtime) in parse_bazel_test_targets(content) {
                let target = if pkg_path == "." {
                    format!("//:{target_name}")
                } else {
                    format!("//{pkg_path}:{target_name}")
                };
                let id = format!("bazel:{target}");
                suites_map.insert(
                    (BuildSystemKind::Bazel, id.clone()),
                    DiscoveredTestSuite {
                        id,
                        build_system: BuildSystemKind::Bazel,
                        module_path: pkg_path.clone(),
                        task_or_target: target,
                        runtime: runtime.to_string(),
                    },
                );
            }
        }
    }

    // 4. Assemble Python suites
    let has_python_project =
        has_uv || has_poetry || has_pytest || has_unittest_signal || !python_test_files.is_empty();
    if has_python_project {
        if has_uv {
            build_systems.insert(BuildSystemKind::PythonUv);
        }
        if has_poetry {
            build_systems.insert(BuildSystemKind::PythonPoetry);
        }
        if has_pytest
            || (!has_uv && !has_poetry && !has_unittest_signal && !python_test_files.is_empty())
        {
            build_systems.insert(BuildSystemKind::PythonPytest);
        }
        if has_unittest_signal && !has_pytest && !has_uv && !has_poetry {
            build_systems.insert(BuildSystemKind::PythonUnittest);
        }

        let primary_py_system = if has_uv {
            BuildSystemKind::PythonUv
        } else if has_poetry {
            BuildSystemKind::PythonPoetry
        } else if has_pytest || !has_unittest_signal {
            BuildSystemKind::PythonPytest
        } else {
            BuildSystemKind::PythonUnittest
        };

        for rel_file in &python_test_files {
            let module_path = Path::new(rel_file)
                .parent()
                .map(normalize_rel_path)
                .unwrap_or_else(|| ".".to_string());
            let id = format!("python:{rel_file}");
            suites_map.insert(
                (primary_py_system, id.clone()),
                DiscoveredTestSuite {
                    id,
                    build_system: primary_py_system,
                    module_path,
                    task_or_target: rel_file.clone(),
                    runtime: "python".to_string(),
                },
            );
        }

        if python_test_files.is_empty() {
            for tests_dir in &python_tests_dirs {
                let id = format!("python:{tests_dir}");
                suites_map.insert(
                    (primary_py_system, id.clone()),
                    DiscoveredTestSuite {
                        id,
                        build_system: primary_py_system,
                        module_path: tests_dir.clone(),
                        task_or_target: tests_dir.clone(),
                        runtime: "python".to_string(),
                    },
                );
            }
        }
    }

    let jdk_homes: Vec<String> = discover_jdk_homes(repo_root).into_iter().collect();
    let python_venvs: Vec<String> = discover_python_venvs(repo_root).into_iter().collect();

    Ok(DiscoveryManifest {
        repo_root: repo_root.to_string_lossy().into_owned(),
        build_systems: build_systems.into_iter().collect(),
        suites: suites_map.into_values().collect(),
        jdk_homes,
        python_venvs,
        port_isolation_default: true,
    })
}

// ---------------------------------------------------------------------------
// Phase 1: RiskProfile & Tier-2.5 Bipartite Pure(t) Pruner
// ---------------------------------------------------------------------------

/// Multi-axis static/dynamic risk feature vector for a single test.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RiskVector {
    pub threads: u32,
    pub async_tasks: u32,
    pub locks_atomics: u32,
    pub timers_clocks: u32,
    pub rng_hash: u32,
    pub io_net_db: u32,
    pub static_writes: u32,
    pub static_reads: u32,
    pub file_writes: u32,
    pub file_reads: u32,
}

impl RiskVector {
    /// Returns `true` if any concurrency, timing, RNG/hash, or external I/O signal is present.
    pub fn has_concurrency_or_nondeterminism(&self) -> bool {
        self.threads > 0
            || self.async_tasks > 0
            || self.locks_atomics > 0
            || self.timers_clocks > 0
            || self.rng_hash > 0
            || self.io_net_db > 0
    }

    /// Returns `true` iff the test exhibits no concurrency/nondeterminism and performs no
    /// static or file writes. (Note: a test that only reads shared state may still be an
    /// order-pollution victim and must be checked against the bipartite pollution graph.)
    pub fn is_intrinsically_pure(&self) -> bool {
        !self.has_concurrency_or_nondeterminism() && self.static_writes == 0 && self.file_writes == 0
    }

    /// Weighted heuristic risk score used to prioritize risky tests.
    pub fn risk_score(&self) -> f64 {
        (self.threads as f64) * 3.0
            + (self.async_tasks as f64) * 2.5
            + (self.locks_atomics as f64) * 2.5
            + (self.timers_clocks as f64) * 2.0
            + (self.rng_hash as f64) * 1.5
            + (self.io_net_db as f64) * 2.0
            + (self.static_writes as f64) * 2.0
            + (self.static_reads as f64) * 0.5
            + (self.file_writes as f64) * 1.5
            + (self.file_reads as f64) * 0.5
    }
}

/// Risk profile and shared-state footprint for a single test.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestRiskProfile {
    pub test_id: String,
    pub risk: RiskVector,
    pub avg_cost_ms: f64,
    pub static_written_keys: BTreeSet<String>,
    pub static_read_keys: BTreeSet<String>,
    pub file_written_paths: BTreeSet<String>,
    pub file_read_paths: BTreeSet<String>,
    /// `true` when static analysis encountered uncertain shared-state mutations or unanalyzed code.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub risk_unknown: bool,
}

/// Directed `(Writer -> Reader)` order-pollution dependency edge over a shared key or file.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PollutionEdge {
    pub writer_test: String,
    pub reader_test: String,
    pub resource_key: String,
    pub resource_kind: String,
}

/// Output of the Tier-2.5 bipartite `Pure(t)` pruner.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PruneReport {
    pub total_tests: usize,
    pub pruned_pure_tests: Vec<String>,
    pub retained_for_concurrency: Vec<String>,
    pub retained_for_order_pollution: Vec<String>,
    pub pollution_edges: Vec<PollutionEdge>,
    pub prune_ratio: f64,
}

fn collect_bipartite_edges<'a, FWriter, FReader>(
    profiles: &'a [TestRiskProfile],
    resource_kind: &str,
    get_written: FWriter,
    get_read: FReader,
    edges: &mut BTreeSet<PollutionEdge>,
) where
    FWriter: Fn(&'a TestRiskProfile) -> &'a BTreeSet<String>,
    FReader: Fn(&'a TestRiskProfile) -> &'a BTreeSet<String>,
{
    let mut writers_by_key: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut readers_by_key: BTreeMap<&str, Vec<&str>> = BTreeMap::new();

    for p in profiles {
        for key in get_written(p) {
            writers_by_key
                .entry(key.as_str())
                .or_default()
                .push(p.test_id.as_str());
        }
        for key in get_read(p) {
            readers_by_key
                .entry(key.as_str())
                .or_default()
                .push(p.test_id.as_str());
        }
    }

    for (key, writers) in writers_by_key {
        if let Some(readers) = readers_by_key.get(key) {
            for &writer_id in &writers {
                for &reader_id in readers {
                    if writer_id != reader_id {
                        edges.insert(PollutionEdge {
                            writer_test: writer_id.to_string(),
                            reader_test: reader_id.to_string(),
                            resource_key: key.to_string(),
                            resource_kind: resource_kind.to_string(),
                        });
                    }
                }
            }
        }
    }
}

/// Builds the exact deduplicated, sorted bipartite `(Writer -> Reader)` pollution graph
/// across static keys (`resource_kind = "static"`) and file paths (`resource_kind = "file"`).
pub fn build_pollution_graph(profiles: &[TestRiskProfile]) -> Vec<PollutionEdge> {
    let mut edges = BTreeSet::new();
    collect_bipartite_edges(
        profiles,
        "static",
        |p| &p.static_written_keys,
        |p| &p.static_read_keys,
        &mut edges,
    );
    collect_bipartite_edges(
        profiles,
        "file",
        |p| &p.file_written_paths,
        |p| &p.file_read_paths,
        &mut edges,
    );
    edges.into_iter().collect()
}

impl PruneReport {
    /// Recomputes `prune_ratio` from `pruned_pure_tests.len()` and `total_tests`.
    pub fn recompute_prune_ratio(&mut self) {
        self.prune_ratio = if self.total_tests == 0 {
            0.0
        } else {
            self.pruned_pure_tests.len() as f64 / self.total_tests as f64
        };
    }
}

/// Tier-2.5 Bipartite `Pure(t)` Pruner.
///
/// Only tests that are `is_intrinsically_pure()` AND do not participate in any
/// `(Writer -> Reader)` pollution edge are pruned. Pure-looking victim tests that read
/// a static key or file written by another test are always retained for order-pollution testing.
pub fn prune_pure_tests(profiles: &[TestRiskProfile]) -> PruneReport {
    prune_pure_tests_excluding_unknown(profiles, &BTreeSet::new())
}

/// Tier-2.5 Bipartite `Pure(t)` Pruner excluding tests whose static risk profile is unknown
/// (`risk_unknown == true`) so neither `pruned_pure_tests` nor `prune_ratio` counts them as pruned.
pub fn prune_pure_tests_excluding_unknown(
    profiles: &[TestRiskProfile],
    unknown_test_ids: &BTreeSet<String>,
) -> PruneReport {
    let total_tests = profiles.len();
    let pollution_edges = build_pollution_graph(profiles);

    let mut pollution_participants: BTreeSet<&str> = BTreeSet::new();
    for edge in &pollution_edges {
        pollution_participants.insert(edge.writer_test.as_str());
        pollution_participants.insert(edge.reader_test.as_str());
    }

    let mut pruned_pure = BTreeSet::new();
    let mut retained_conc = BTreeSet::new();
    let mut retained_pollution = BTreeSet::new();

    for p in profiles {
        let is_unknown = unknown_test_ids.contains(&p.test_id) || p.risk_unknown;
        let has_conc = p.risk.has_concurrency_or_nondeterminism();
        let has_writes = p.risk.static_writes > 0
            || p.risk.file_writes > 0
            || !p.static_written_keys.is_empty()
            || !p.file_written_paths.is_empty();
        let in_pollution = pollution_participants.contains(p.test_id.as_str()) || has_writes;

        if has_conc {
            retained_conc.insert(p.test_id.clone());
        }
        if in_pollution {
            retained_pollution.insert(p.test_id.clone());
        }
        if !is_unknown
            && p.risk.is_intrinsically_pure()
            && !in_pollution
        {
            pruned_pure.insert(p.test_id.clone());
        }
    }

    let mut report = PruneReport {
        total_tests,
        pruned_pure_tests: pruned_pure.into_iter().collect(),
        retained_for_concurrency: retained_conc.into_iter().collect(),
        retained_for_order_pollution: retained_pollution.into_iter().collect(),
        pollution_edges,
        prune_ratio: 0.0,
    };
    report.recompute_prune_ratio();
    report
}

// ---------------------------------------------------------------------------
// Phase 2: ThompsonBanditAllocator
// ---------------------------------------------------------------------------

/// Perturbation/exploration arms controlled by the Thompson Sampling bandit.
#[derive(
    Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ProbeArm {
    PosSchedule,
    SurgicalSchedule,
    SyncPRaceWitness,
    StaleReadsWeakCas,
    NonDexShuffle,
    ClockDeadlineMargin,
    TuscanOrder,
}

impl ProbeArm {
    pub const ALL: [ProbeArm; 7] = [
        ProbeArm::PosSchedule,
        ProbeArm::SurgicalSchedule,
        ProbeArm::SyncPRaceWitness,
        ProbeArm::StaleReadsWeakCas,
        ProbeArm::NonDexShuffle,
        ProbeArm::ClockDeadlineMargin,
        ProbeArm::TuscanOrder,
    ];

    pub fn default_cost_ms(self) -> f64 {
        match self {
            ProbeArm::NonDexShuffle => 50.0,
            ProbeArm::ClockDeadlineMargin => 80.0,
            ProbeArm::TuscanOrder => 100.0,
            ProbeArm::PosSchedule => 150.0,
            ProbeArm::StaleReadsWeakCas => 200.0,
            ProbeArm::SurgicalSchedule => 250.0,
            ProbeArm::SyncPRaceWitness => 300.0,
        }
    }
}

/// Posterior Beta parameters and EMA cost estimate for a single [`ProbeArm`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArmStats {
    pub arm: ProbeArm,
    pub alpha: f64,
    pub beta: f64,
    pub pulls: u64,
    pub hits: u64,
    pub ema_cost_ms: f64,
}

/// Deterministic cost-normalized Beta-Bernoulli Thompson Sampling allocator
/// seeded purely via [`SplitMix64`] with zero OS entropy.
#[derive(Clone, Debug)]
pub struct ThompsonBanditAllocator {
    rng: SplitMix64,
    arms: BTreeMap<ProbeArm, ArmStats>,
}

impl ThompsonBanditAllocator {
    /// Creates a new allocator with uniform Beta(1, 1) priors and default arm costs.
    pub fn new(seed: u64) -> Self {
        let mut arms = BTreeMap::new();
        for arm in ProbeArm::ALL {
            arms.insert(
                arm,
                ArmStats {
                    arm,
                    alpha: 1.0,
                    beta: 1.0,
                    pulls: 0,
                    hits: 0,
                    ema_cost_ms: arm.default_cost_ms(),
                },
            );
        }
        Self {
            rng: SplitMix64::new(seed),
            arms,
        }
    }

    /// Creates a new allocator with uniform Beta(1, 1) priors and caller-supplied initial costs.
    pub fn with_initial_costs(seed: u64, costs_ms: &BTreeMap<ProbeArm, f64>) -> Self {
        let mut alloc = Self::new(seed);
        for (arm, &cost) in costs_ms {
            if let Some(stats) = alloc.arms.get_mut(arm) {
                if cost.is_finite() && cost > 0.0 {
                    stats.ema_cost_ms = cost;
                }
            }
        }
        alloc
    }

    /// Uniform sample strictly in the open interval `(0.0, 1.0)`.
    fn next_open_unit(&mut self) -> f64 {
        let r = self.rng.next_u64() >> 11;
        ((r as f64) + 0.5) * (1.0 / 9_007_199_254_740_992.0)
    }

    /// Deterministic Box-Muller standard normal `N(0, 1)` variate.
    fn sample_standard_normal(&mut self) -> f64 {
        let u1 = self.next_open_unit();
        let u2 = self.next_open_unit();
        let r = (-2.0 * u1.ln()).sqrt();
        let theta = 2.0 * std::f64::consts::PI * u2;
        r * theta.cos()
    }

    /// Marsaglia-Tsang `Gamma(k, 1)` sampler with Ahrens-Dieter boost for `k < 1`.
    fn sample_gamma(&mut self, shape: f64) -> f64 {
        let k = if shape.is_finite() && shape > 1e-6 {
            shape
        } else {
            1e-6
        };

        if k < 1.0 {
            let g = self.sample_gamma(k + 1.0);
            let u = self.next_open_unit();
            return g * u.powf(1.0 / k);
        }

        let d = k - 1.0 / 3.0;
        let c = 1.0 / (9.0 * d).sqrt();
        loop {
            let x = self.sample_standard_normal();
            let v_lin = 1.0 + c * x;
            if v_lin <= 0.0 {
                continue;
            }
            let v = v_lin * v_lin * v_lin;
            let u = self.next_open_unit();
            let x2 = x * x;
            if u < 1.0 - 0.0331 * (x2 * x2) {
                return d * v;
            }
            if u.ln() < 0.5 * x2 + d * (1.0 - v + v.ln()) {
                return d * v;
            }
        }
    }

    /// `Beta(alpha, beta) = X / (X + Y)` where `X ~ Gamma(alpha, 1)`, `Y ~ Gamma(beta, 1)`.
    fn sample_beta(&mut self, alpha: f64, beta: f64) -> f64 {
        let x = self.sample_gamma(alpha);
        let y = self.sample_gamma(beta);
        let denom = x + y;
        if denom <= 0.0 || !denom.is_finite() {
            0.5
        } else {
            (x / denom).clamp(0.0, 1.0)
        }
    }

    /// Selects the highest-scoring eligible arm using `theta / sqrt(max(ema_cost_ms, 1.0))`,
    /// breaking ties deterministically by `ProbeArm` enum order.
    pub fn select_arm(&mut self, eligible: &[ProbeArm]) -> Option<ProbeArm> {
        if eligible.is_empty() {
            return None;
        }

        let unique_eligible: BTreeSet<ProbeArm> = eligible.iter().copied().collect();
        let mut best: Option<(ProbeArm, f64)> = None;

        for arm in unique_eligible {
            let Some(stats) = self.arms.get(&arm).cloned() else {
                continue;
            };
            let theta = self.sample_beta(stats.alpha, stats.beta);
            let score = theta / stats.ema_cost_ms.max(1.0).sqrt();

            match best {
                None => best = Some((arm, score)),
                Some((_, best_score)) => {
                    // Strict `>` preserves earlier `ProbeArm` enum order on exact ties.
                    if score > best_score {
                        best = Some((arm, score));
                    }
                }
            }
        }

        best.map(|(arm, _)| arm)
    }

    /// Updates posterior Beta parameters and EMA cost after executing a probe on `arm`.
    pub fn record_outcome(&mut self, arm: ProbeArm, found_flake: bool, cost_ms: f64) {
        if let Some(stats) = self.arms.get_mut(&arm) {
            if found_flake {
                stats.alpha += 1.0;
                stats.hits += 1;
            } else {
                stats.beta += 1.0;
            }
            stats.pulls += 1;
            if cost_ms.is_finite() && cost_ms >= 0.0 {
                stats.ema_cost_ms = 0.3 * cost_ms + 0.7 * stats.ema_cost_ms;
            }
        }
    }

    /// Allocates a sequence of `total_probes` selections across `eligible` arms.
    pub fn allocate_budget(&mut self, total_probes: usize, eligible: &[ProbeArm]) -> Vec<ProbeArm> {
        let mut plan = Vec::with_capacity(total_probes);
        for _ in 0..total_probes {
            match self.select_arm(eligible) {
                Some(arm) => plan.push(arm),
                None => break,
            }
        }
        plan
    }

    /// Returns a read-only view of posterior statistics for all arms.
    pub fn arm_stats(&self) -> &BTreeMap<ProbeArm, ArmStats> {
        &self.arms
    }

    /// Determines the subset of [`ProbeArm`]s applicable to `profile`.
    pub fn eligible_arms_for_profile(
        profile: &TestRiskProfile,
        in_pollution_graph: bool,
    ) -> Vec<ProbeArm> {
        let r = &profile.risk;
        let has_scheduling = r.threads > 0 || r.async_tasks > 0 || r.locks_atomics > 0;
        let has_sync_or_mem = r.threads > 0 || r.locks_atomics > 0;
        let has_nondex = r.rng_hash > 0;
        let has_time_margin = r.timers_clocks > 0 || r.async_tasks > 0 || r.io_net_db > 0;
        let has_order_surface = in_pollution_graph
            || profile.risk_unknown
            || r.static_writes > 0
            || r.static_reads > 0
            || r.file_writes > 0
            || r.file_reads > 0
            || !profile.static_written_keys.is_empty()
            || !profile.static_read_keys.is_empty()
            || !profile.file_written_paths.is_empty()
            || !profile.file_read_paths.is_empty();

        let mut eligible = Vec::new();
        for arm in ProbeArm::ALL {
            let include = match arm {
                ProbeArm::PosSchedule | ProbeArm::SurgicalSchedule => has_scheduling,
                ProbeArm::SyncPRaceWitness | ProbeArm::StaleReadsWeakCas => has_sync_or_mem,
                ProbeArm::NonDexShuffle => has_nondex,
                ProbeArm::ClockDeadlineMargin => has_time_margin,
                ProbeArm::TuscanOrder => has_order_surface,
            };
            if include {
                eligible.push(arm);
            }
        }
        eligible
    }
}

// ---------------------------------------------------------------------------
// Phase 3: QuarantineGate & rewind-proof/v1 Ranked Report
// ---------------------------------------------------------------------------

/// Schema version identifier for `UnleashProofReport`.
pub const PROOF_REPORT_SCHEMA_VERSION: &str = "rewind-proof/v1";

/// Candidate flake awaiting zero-false-positive quarantine evaluation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlakeCandidate {
    pub test_id: String,
    pub arm: ProbeArm,
    pub axis: FlakeAxis,
    pub outcomes: OutcomeBreakdown,
    pub has_counterfactual_twin_proof: bool,
    pub pass_twin_hash: Option<String>,
    pub fail_twin_hash: Option<String>,
    pub minimal_witness: Option<String>,
    pub reproducible_event_hash: Option<String>,
    pub replay_verified: bool,
    pub culprit_loc: Option<String>,
    pub severity_score: f64,
    /// Store run id of the passing counterfactual twin (`pass_twin_hash` must match it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pass_twin_run_id: Option<String>,
    /// Store run id of the failing twin (`fail_twin_hash` must match it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fail_twin_run_id: Option<String>,
    /// Store run id of the independent re-execution of the failing request
    /// (`reproducible_event_hash` must match it and equal `fail_twin_hash`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_run_id: Option<String>,
    /// Flake category the hunter attributed this failure to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<FlakeCategory>,
    /// Probe variant that exposed the failure (e.g. `tz=Pacific/Kiritimati`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    /// Seed of the failing probe.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<u64>,
    /// Failure message of the failing twin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    /// Targets of the failing request, in execution order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repro_targets: Vec<String>,
    /// CLI flags that reproduce the failing request.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repro_flags: Vec<String>,
    /// Test that pollutes shared state before an order-dependent victim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub polluter: Option<String>,
    /// Module (test-class root) the test was found in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module: Option<String>,
}

/// Verified facts about one stored run, used to check a candidate's claims against
/// evidence instead of trusting them.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RunEvidence {
    pub outcome: OutcomeClass,
    pub event_hash: String,
    pub target: String,
    pub module: Option<String>,
    pub inputs_hash: Option<String>,
    /// Test methods explicitly recorded as passing (`ASSERTION_ENTRY` with empty detail) in this run.
    pub passed_tests: BTreeSet<String>,
    /// Test methods explicitly recorded as failing (`ASSERTION_ENTRY` with non-empty detail) in this run.
    pub failed_tests: BTreeSet<String>,
}

/// Source of [`RunEvidence`] (normally the run store).
pub trait RunEvidenceSource {
    fn lookup_run(&self, run_id: &str) -> Option<RunEvidence>;
}

impl RunEvidenceSource for BTreeMap<String, RunEvidence> {
    fn lookup_run(&self, run_id: &str) -> Option<RunEvidence> {
        self.get(run_id).cloned()
    }
}

impl RunEvidenceSource for RunStore {
    fn lookup_run(&self, run_id: &str) -> Option<RunEvidence> {
        let id = run_id.trim();
        if id.is_empty() {
            return None;
        }
        let (record, run_dir) = self.read_run_record(id).ok()?;
        // A prefix match is not evidence for the claimed id.
        if record.run_id != id {
            return None;
        }
        let mut passed_tests = BTreeSet::new();
        let mut failed_tests = BTreeSet::new();
        if let Ok((events, _)) = self.read_run_events(&run_dir) {
            for ev in events {
                if ev.op == "ASSERTION_ENTRY" && !ev.res.is_empty() {
                    if ev.detail.is_empty() {
                        passed_tests.insert(ev.res);
                    } else {
                        failed_tests.insert(ev.res);
                    }
                }
            }
        }
        for failed in &failed_tests {
            passed_tests.remove(failed);
        }
        Some(RunEvidence {
            outcome: classify_outcome(&record),
            event_hash: record.event_hash.clone(),
            target: record.target.clone(),
            module: None,
            inputs_hash: (!record.inputs_hash.trim().is_empty()).then(|| record.inputs_hash.clone()),
            passed_tests,
            failed_tests,
        })
    }
}

fn test_entry_class(entry: &str) -> &str {
    entry.split('#').next().unwrap_or(entry).trim()
}

/// Returns `true` when a run `target` (whitespace-separated `Class` / `Class#method` parts)
/// executed the class that owns `test_id`.
fn target_covers_test(target: &str, test_id: &str) -> bool {
    let class = test_entry_class(test_id);
    if class.is_empty() {
        return false;
    }
    let test_has_method = test_id.contains('#');
    target.split_whitespace().any(|part| {
        if test_has_method {
            part == test_id || part == class
        } else {
            part == class || test_entry_class(part) == class
        }
    })
}

/// Returns `true` when every whitespace-separated target token in `target` equals `test_id`.
fn target_exclusively_method(target: &str, test_id: &str) -> bool {
    let mut parts = target.split_whitespace().peekable();
    parts.peek().is_some() && parts.all(|part| part == test_id)
}

/// Returns `true` when every whitespace-separated target token in `target` belongs to `class_name`.
fn target_is_single_class(target: &str, class_name: &str) -> bool {
    let mut parts = target.split_whitespace().peekable();
    parts.peek().is_some() && parts.all(|part| test_entry_class(part) == class_name)
}

/// Checks every run id a candidate cites against `evidence`. Returns `Err(detail)` when any
/// claim cannot be verified.
fn verify_run_evidence(
    candidate: &FlakeCandidate,
    evidence: &dyn RunEvidenceSource,
) -> std::result::Result<(), String> {
    let fail_id = non_empty_trimmed(&candidate.fail_twin_run_id)
        .ok_or_else(|| "no_run_evidence: failTwinRunId is missing".to_string())?;
    let pass_id = non_empty_trimmed(&candidate.pass_twin_run_id)
        .ok_or_else(|| "no_run_evidence: passTwinRunId is missing".to_string())?;
    let replay_id = non_empty_trimmed(&candidate.replay_run_id)
        .ok_or_else(|| "no_run_evidence: replayRunId is missing".to_string())?;
    if fail_id == pass_id || fail_id == replay_id || pass_id == replay_id {
        return Err("no_run_evidence: pass/fail/replay run ids must be distinct runs".to_string());
    }
    let cand_module = non_empty_trimmed(&candidate.module);
    let check = |id: &str,
                 role: &str,
                 want: OutcomeClass,
                 claimed_hash: Option<&str>|
     -> std::result::Result<RunEvidence, String> {
        let ev = evidence
            .lookup_run(id)
            .ok_or_else(|| format!("no_run_evidence: {role} run {id} not found in the run store"))?;
        if ev.outcome != want {
            return Err(format!(
                "no_run_evidence: {role} run {id} is {} (claimed {})",
                ev.outcome, want
            ));
        }
        match claimed_hash {
            Some(h) if h == ev.event_hash => {}
            _ => {
                return Err(format!(
                    "no_run_evidence: {role} run {id} eventHash {} does not match the claim",
                    ev.event_hash
                ))
            }
        }
        if !target_covers_test(&ev.target, &candidate.test_id) {
            return Err(format!(
                "no_run_evidence: {role} run {id} target '{}' does not execute {}",
                ev.target, candidate.test_id
            ));
        }
        if let (Some(cm), Some(em)) = (cand_module, non_empty_trimmed(&ev.module)) {
            if cm != em {
                return Err(format!(
                    "no_run_evidence: {role} run {id} belongs to module '{em}' (candidate is in '{cm}')"
                ));
            }
        }
        Ok(ev)
    };
    let verify_failure_attribution =
        |role: &str, id: &str, ev: &RunEvidence| -> std::result::Result<(), String> {
            if !candidate.test_id.contains('#') {
                let class_name = candidate.test_id.trim();
                let class_has_failure = ev
                    .failed_tests
                    .iter()
                    .any(|t| test_entry_class(t) == class_name);
                if !class_has_failure {
                    let missing_results =
                        ev.failed_tests.is_empty() && ev.passed_tests.is_empty();
                    if !(missing_results && target_is_single_class(&ev.target, class_name)) {
                        return Err(format!(
                            "no_run_evidence: {role} run {id} target '{}' lacks failing execution evidence for class {class_name}",
                            ev.target
                        ));
                    }
                }
                return Ok(());
            }
            if ev.passed_tests.contains(&candidate.test_id) {
                return Err(format!(
                    "no_run_evidence: {role} run {id} recorded {} as passing",
                    candidate.test_id
                ));
            }
            let explicit_method_target = target_exclusively_method(&ev.target, &candidate.test_id);
            if !explicit_method_target && !ev.failed_tests.contains(&candidate.test_id) {
                return Err(format!(
                    "no_run_evidence: {role} run {id} target '{}' is class-level and lacks failing execution evidence for {}",
                    ev.target, candidate.test_id
                ));
            }
            if !ev.failed_tests.is_empty() && !ev.failed_tests.contains(&candidate.test_id) {
                return Err(format!(
                    "no_run_evidence: {role} run {id} did not record failing execution of {}",
                    candidate.test_id
                ));
            }
            Ok(())
        };

    let fail_ev = check(
        fail_id,
        "fail twin",
        OutcomeClass::TargetFailure,
        non_empty_trimmed(&candidate.fail_twin_hash),
    )?;
    verify_failure_attribution("fail twin", fail_id, &fail_ev)?;

    let pass_ev = check(
        pass_id,
        "pass twin",
        OutcomeClass::TargetPass,
        non_empty_trimmed(&candidate.pass_twin_hash),
    )?;
    if candidate.test_id.contains('#') {
        if pass_ev.failed_tests.contains(&candidate.test_id) {
            return Err(format!(
                "no_run_evidence: pass twin run {pass_id} recorded {} as failing",
                candidate.test_id
            ));
        }
        let explicit_method_target = target_exclusively_method(&pass_ev.target, &candidate.test_id);
        if !explicit_method_target && !pass_ev.passed_tests.contains(&candidate.test_id) {
            return Err(format!(
                "no_run_evidence: pass twin run {pass_id} target '{}' is class-level and lacks passing execution evidence for {}",
                pass_ev.target, candidate.test_id
            ));
        }
        if !pass_ev.passed_tests.is_empty() && !pass_ev.passed_tests.contains(&candidate.test_id) {
            return Err(format!(
                "no_run_evidence: pass twin run {pass_id} did not record passing execution of {}",
                candidate.test_id
            ));
        }
    } else {
        let class_name = candidate.test_id.trim();
        let class_has_failure = pass_ev
            .failed_tests
            .iter()
            .any(|t| test_entry_class(t) == class_name);
        if class_has_failure {
            return Err(format!(
                "no_run_evidence: pass twin run {pass_id} recorded failure in class {class_name}"
            ));
        }
        let class_has_pass = pass_ev
            .passed_tests
            .iter()
            .any(|t| test_entry_class(t) == class_name);
        if !class_has_pass {
            let missing_results =
                pass_ev.failed_tests.is_empty() && pass_ev.passed_tests.is_empty();
            if !(missing_results && target_is_single_class(&pass_ev.target, class_name)) {
                return Err(format!(
                    "no_run_evidence: pass twin run {pass_id} target '{}' lacks passing execution evidence for class {class_name}",
                    pass_ev.target
                ));
            }
        }
    }
    let replay_ev = check(
        replay_id,
        "replay",
        OutcomeClass::TargetFailure,
        non_empty_trimmed(&candidate.reproducible_event_hash),
    )?;
    verify_failure_attribution("replay", replay_id, &replay_ev)?;
    let mods: BTreeSet<&str> = [&fail_ev, &pass_ev, &replay_ev]
        .into_iter()
        .filter_map(|e| non_empty_trimmed(&e.module))
        .collect();
    if mods.len() > 1 {
        return Err(format!(
            "no_run_evidence: pass/fail/replay runs span distinct modules ({})",
            mods.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    let hashes: BTreeSet<&str> = [&fail_ev, &pass_ev, &replay_ev]
        .into_iter()
        .filter_map(|e| non_empty_trimmed(&e.inputs_hash))
        .collect();
    if hashes.len() > 1 {
        return Err(
            "no_run_evidence: pass/fail/replay runs have mismatched inputsHash (cross-module or recompiled runs)"
                .to_string(),
        );
    }
    Ok(())
}

/// Individual gate verification result within [`QuarantineDecision`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GateCheckResult {
    pub gate_name: String,
    pub passed: bool,
    pub detail: String,
}

/// Verdict produced by evaluating all 5 zero-FP quarantine gates on a [`FlakeCandidate`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuarantineDecision {
    pub test_id: String,
    pub admitted: bool,
    pub gates: Vec<GateCheckResult>,
    pub rank_score: f64,
    /// Short machine-readable rejection reason (`no_run_evidence`, or the first failed gate).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reject_reason: Option<String>,
}

/// Top-level `rewind-proof/v1` ranked report emitted by Phase 3.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnleashProofReport {
    pub schema_version: String,
    pub admitted_flakes: Vec<FlakeCandidate>,
    pub rejected_candidates: Vec<QuarantineDecision>,
    pub prune_report: PruneReport,
}

fn non_empty_trimmed(opt: &Option<String>) -> Option<&str> {
    opt.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

/// Evaluates the zero-false-positive quarantine gates on `candidate`.
///
/// Every claim is checked against `evidence` (normally the run store): the fail twin, pass
/// twin and replay runs must exist, have the claimed outcome classes and event hashes, and
/// execute the candidate's test class. A candidate that cites no verifiable run is rejected
/// with reason `no_run_evidence`.
pub fn evaluate_quarantine_gate(
    candidate: &FlakeCandidate,
    evidence: &dyn RunEvidenceSource,
) -> QuarantineDecision {
    let o = &candidate.outcomes;
    // A flake needs at least one observed pass AND one observed failure, and no run whose
    // outcome is invalid (it neither passed nor failed the target).
    let purity_passed = o.target_pass >= 1 && o.target_failure >= 1 && o.invalid_runs() == 0;
    let purity_detail = if purity_passed {
        format!(
            "target_pass={} target_failure={} with zero invalid outcomes",
            o.target_pass, o.target_failure
        )
    } else {
        format!(
            "invalid outcome breakdown: target_pass={} target_failure={} harness_error={} instrumentation_abort={} environment_failure={} target_not_reached={} step_budget_exhausted={}",
            o.target_pass,
            o.target_failure,
            o.harness_error,
            o.instrumentation_abort,
            o.environment_failure,
            o.target_not_reached,
            o.step_budget_exhausted
        )
    };

    let pass_hash = non_empty_trimmed(&candidate.pass_twin_hash);
    let fail_hash = non_empty_trimmed(&candidate.fail_twin_hash);
    let pass_run = non_empty_trimmed(&candidate.pass_twin_run_id);
    let fail_run = non_empty_trimmed(&candidate.fail_twin_run_id);
    let twin_passed = candidate.has_counterfactual_twin_proof
        && matches!((pass_hash, fail_hash), (Some(p), Some(f)) if p != f)
        && matches!((pass_run, fail_run), (Some(p), Some(f)) if p != f);
    let twin_detail = if twin_passed {
        "distinct counterfactual pass and fail twin hashes with evidence run ids".to_string()
    } else {
        "missing counterfactual twin proof, pass/fail twin hashes missing/identical, or twin run ids missing"
            .to_string()
    };

    let witness_passed = non_empty_trimmed(&candidate.minimal_witness).is_some();
    let witness_detail = if witness_passed {
        "minimal failing witness present".to_string()
    } else {
        "minimal witness is missing or empty".to_string()
    };

    let replay_hash = non_empty_trimmed(&candidate.reproducible_event_hash);
    let replay_passed = candidate.replay_verified
        && matches!((replay_hash, fail_hash), (Some(r), Some(f)) if r == f);
    let replay_detail = if replay_passed {
        "deterministic replay reproduced the fail twin's event hash".to_string()
    } else {
        "replay_verified is false or reproducible_event_hash is missing / differs from fail_twin_hash"
            .to_string()
    };

    let (evidence_passed, evidence_detail) = match verify_run_evidence(candidate, evidence) {
        Ok(()) => (
            true,
            "fail twin, pass twin and replay runs verified in the run store".to_string(),
        ),
        Err(detail) => (false, detail),
    };

    let culprit_passed = non_empty_trimmed(&candidate.culprit_loc).is_some();
    let culprit_detail = if culprit_passed {
        "structured culprit source location attributed".to_string()
    } else {
        "culprit_loc is missing or empty".to_string()
    };

    let gates = vec![
        GateCheckResult {
            gate_name: "outcome_class_purity".to_string(),
            passed: purity_passed,
            detail: purity_detail,
        },
        GateCheckResult {
            gate_name: "counterfactual_twin_proof".to_string(),
            passed: twin_passed,
            detail: twin_detail,
        },
        GateCheckResult {
            gate_name: "minimal_witness_present".to_string(),
            passed: witness_passed,
            detail: witness_detail,
        },
        GateCheckResult {
            gate_name: "reproducible_event_hash".to_string(),
            passed: replay_passed,
            detail: replay_detail,
        },
        GateCheckResult {
            gate_name: "structured_culprit_attribution".to_string(),
            passed: culprit_passed,
            detail: culprit_detail,
        },
        GateCheckResult {
            gate_name: "run_evidence".to_string(),
            passed: evidence_passed,
            detail: evidence_detail,
        },
    ];

    let admitted = gates.iter().all(|g| g.passed);
    let rank_score = if admitted {
        candidate.severity_score
    } else {
        0.0
    };
    let reject_reason = if admitted {
        None
    } else if !evidence_passed {
        Some("no_run_evidence".to_string())
    } else {
        gates.iter().find(|g| !g.passed).map(|g| g.gate_name.clone())
    };

    QuarantineDecision {
        test_id: candidate.test_id.clone(),
        admitted,
        gates,
        rank_score,
        reject_reason,
    }
}

/// Legacy entry point without a run store: every candidate's evidence is looked up in an
/// empty source, so nothing is admitted (each rejection says `no_run_evidence`).
pub fn build_ranked_proof_report(
    candidates: Vec<FlakeCandidate>,
    prune_report: PruneReport,
) -> UnleashProofReport {
    build_verified_proof_report(candidates, prune_report, &BTreeMap::<String, RunEvidence>::new())
}

/// Evaluates all candidates through [`evaluate_quarantine_gate`] against stored run
/// evidence and constructs a deterministically ranked `rewind-proof/v1` report.
pub fn build_verified_proof_report(
    candidates: Vec<FlakeCandidate>,
    prune_report: PruneReport,
    evidence: &dyn RunEvidenceSource,
) -> UnleashProofReport {
    let mut admitted_flakes = Vec::new();
    let mut rejected_candidates = Vec::new();

    for candidate in candidates {
        let decision = evaluate_quarantine_gate(&candidate, evidence);
        if decision.admitted {
            admitted_flakes.push(candidate);
        } else {
            rejected_candidates.push(decision);
        }
    }

    admitted_flakes.sort_by(|a, b| {
        b.severity_score
            .total_cmp(&a.severity_score)
            .then_with(|| a.test_id.cmp(&b.test_id))
    });
    rejected_candidates.sort_by(|a, b| a.test_id.cmp(&b.test_id));

    UnleashProofReport {
        schema_version: PROOF_REPORT_SCHEMA_VERSION.to_string(),
        admitted_flakes,
        rejected_candidates,
        prune_report,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn write_file(base: &Path, rel: &str, content: &str) {
        let path = base.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    fn make_passing_candidate(test_id: &str, severity_score: f64) -> FlakeCandidate {
        FlakeCandidate {
            test_id: test_id.to_string(),
            arm: ProbeArm::PosSchedule,
            axis: FlakeAxis::ThreadOrAsyncScheduleRace,
            outcomes: OutcomeBreakdown {
                target_pass: 19,
                target_failure: 1,
                instrumentation_abort: 0,
                environment_failure: 0,
                harness_error: 0,
                target_not_reached: 0,
                step_budget_exhausted: 0,
            },
            has_counterfactual_twin_proof: true,
            pass_twin_hash: Some("hash-pass-aaa".to_string()),
            fail_twin_hash: Some("hash-fail-bbb".to_string()),
            minimal_witness: Some("switch@step=42:t1->t2".to_string()),
            reproducible_event_hash: Some("hash-fail-bbb".to_string()),
            replay_verified: true,
            culprit_loc: Some("src/Counter.java:27".to_string()),
            severity_score,
            pass_twin_run_id: Some(format!("{test_id}-pass")),
            fail_twin_run_id: Some(format!("{test_id}-fail")),
            replay_run_id: Some(format!("{test_id}-replay")),
            category: None,
            variant: None,
            seed: None,
            failure: None,
            repro_targets: Vec::new(),
            repro_flags: Vec::new(),
            polluter: None,
            module: None,
        }
    }

    /// Store-like evidence that backs every claim of the given candidates.
    fn evidence_for(cands: &[&FlakeCandidate]) -> BTreeMap<String, RunEvidence> {
        let mut ev = BTreeMap::new();
        for c in cands {
            let target = c.test_id.clone();
            if let Some(id) = &c.fail_twin_run_id {
                ev.insert(
                    id.clone(),
                    RunEvidence {
                        outcome: OutcomeClass::TargetFailure,
                        event_hash: c.fail_twin_hash.clone().unwrap_or_default(),
                        target: target.clone(),
                        module: c.module.clone(),
                        inputs_hash: None,
                        passed_tests: BTreeSet::new(),
                        failed_tests: BTreeSet::new(),
                    },
                );
            }
            if let Some(id) = &c.pass_twin_run_id {
                ev.insert(
                    id.clone(),
                    RunEvidence {
                        outcome: OutcomeClass::TargetPass,
                        event_hash: c.pass_twin_hash.clone().unwrap_or_default(),
                        target: target.clone(),
                        module: c.module.clone(),
                        inputs_hash: None,
                        passed_tests: BTreeSet::new(),
                        failed_tests: BTreeSet::new(),
                    },
                );
            }
            if let Some(id) = &c.replay_run_id {
                ev.insert(
                    id.clone(),
                    RunEvidence {
                        outcome: OutcomeClass::TargetFailure,
                        event_hash: c.reproducible_event_hash.clone().unwrap_or_default(),
                        target,
                        module: c.module.clone(),
                        inputs_hash: None,
                        passed_tests: BTreeSet::new(),
                        failed_tests: BTreeSet::new(),
                    },
                );
            }
        }
        ev
    }

    fn failed_gates(d: &QuarantineDecision) -> Vec<&str> {
        d.gates
            .iter()
            .filter(|g| !g.passed)
            .map(|g| g.gate_name.as_str())
            .collect()
    }

    #[test]
    fn phase0_discovers_gradle_multimodule_and_preserves_src_build_package() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        write_file(
            root,
            "settings.gradle.kts",
            r#"
rootProject.name = "acme"
include(":core", ":android-app", ":kmp-shared")
"#,
        );
        write_file(root, "build.gradle.kts", "// root aggregator");
        write_file(root, "core/build.gradle.kts", "plugins { java }");
        write_file(
            root,
            "android-app/build.gradle.kts",
            r#"plugins { id("com.android.application") }"#,
        );
        write_file(
            root,
            "kmp-shared/build.gradle.kts",
            r#"plugins { kotlin("multiplatform") }"#,
        );

        // Ignored root-level build output and .git/.gradle should be skipped
        write_file(root, "build/stale/build.gradle.kts", "plugins { java }");
        write_file(root, "build/stale/test_ignored.py", "def test_x(): pass");
        write_file(root, ".git/hooks/test_ignored.py", "def test_git(): pass");
        write_file(root, ".gradle/cache/test_ignored.py", "def test_gr(): pass");

        // User package named `build` under `src/...` MUST NOT be skipped!
        write_file(
            root,
            "core/src/main/java/com/acme/build/BuildHelper.java",
            "package com.acme.build; class BuildHelper {}",
        );
        write_file(
            root,
            "core/src/test/java/com/acme/build/test_build_smoke.py",
            "def test_build_pkg(): assert True\n",
        );

        // Local JDK inside .jdks/
        write_file(root, ".jdks/temurin-21/bin/java", "#!/bin/sh\n");

        let manifest = discover_project(root).unwrap();
        assert!(manifest.port_isolation_default);
        assert!(manifest.build_systems.contains(&BuildSystemKind::Gradle));

        let tasks: Vec<&str> = manifest
            .suites
            .iter()
            .map(|s| s.task_or_target.as_str())
            .collect();
        assert!(tasks.contains(&":core:test"), "tasks={tasks:?}");
        assert!(
            tasks.contains(&":android-app:testDebugUnitTest"),
            "tasks={tasks:?}"
        );
        assert!(tasks.contains(&":kmp-shared:jvmTest"), "tasks={tasks:?}");
        assert!(!tasks.iter().any(|t| t.contains("stale")));

        // Verify `src/.../build/...` was traversed while `build/stale/` was skipped
        assert!(tasks.contains(&"core/src/test/java/com/acme/build/test_build_smoke.py"));
        assert!(!tasks.contains(&"build/stale/test_ignored.py"));
        assert!(!tasks.contains(&".git/hooks/test_ignored.py"));

        assert!(manifest
            .jdk_homes
            .iter()
            .any(|p| p.ends_with(".jdks/temurin-21") || p.ends_with(".jdks\\temurin-21")));
    }

    #[test]
    fn phase0_discovers_maven_bazel_and_python_uv_repos() {
        // Maven
        let mvn_dir = tempdir().unwrap();
        write_file(
            mvn_dir.path(),
            "pom.xml",
            "<project><packaging>pom</packaging><modules><module>svc</module></modules></project>",
        );
        write_file(mvn_dir.path(), "svc/pom.xml", "<project></project>");
        write_file(
            mvn_dir.path(),
            "svc/src/test/java/SvcTest.java",
            "class SvcTest {}",
        );
        let mvn = discover_project(mvn_dir.path()).unwrap();
        assert_eq!(mvn.build_systems, vec![BuildSystemKind::Maven]);
        assert_eq!(mvn.suites.len(), 1);
        assert_eq!(mvn.suites[0].task_or_target, "-pl svc test");

        // Bazel
        let bzl_dir = tempdir().unwrap();
        write_file(bzl_dir.path(), "MODULE.bazel", "module(name = \"demo\")");
        write_file(
            bzl_dir.path(),
            "pkg/BUILD.bazel",
            r#"
# java_test(name = "commented_out")
java_test(
    name = "race_test",
    srcs = ["RaceTest.java"],
)
py_test(
    name = "py_order_test",
    srcs = ["order_test.py"],
)
"#,
        );
        let bzl = discover_project(bzl_dir.path()).unwrap();
        assert_eq!(bzl.build_systems, vec![BuildSystemKind::Bazel]);
        let bzl_targets: Vec<(&str, &str)> = bzl
            .suites
            .iter()
            .map(|s| (s.task_or_target.as_str(), s.runtime.as_str()))
            .collect();
        assert_eq!(
            bzl_targets,
            vec![
                ("//pkg:py_order_test", "python"),
                ("//pkg:race_test", "jvm"),
            ]
        );

        // Python uv + pytest + .venv
        let py_dir = tempdir().unwrap();
        write_file(py_dir.path(), "uv.lock", "version = 1\n");
        write_file(
            py_dir.path(),
            "pyproject.toml",
            "[project]\nname = \"demo\"\n[tool.pytest.ini_options]\ntestpaths = [\"tests\"]\n",
        );
        write_file(py_dir.path(), "tests/test_alpha.py", "def test_a(): pass\n");
        write_file(py_dir.path(), "tests/beta_test.py", "def test_b(): pass\n");
        write_file(py_dir.path(), ".venv/pyvenv.cfg", "home = /usr/bin\n");
        let py = discover_project(py_dir.path()).unwrap();
        assert!(py.build_systems.contains(&BuildSystemKind::PythonUv));
        assert!(py.build_systems.contains(&BuildSystemKind::PythonPytest));
        assert_eq!(py.suites.len(), 2);
        assert!(py
            .python_venvs
            .iter()
            .any(|v| v.ends_with(".venv")));
    }

    #[test]
    fn phase1_tier25_pruner_preserves_order_pollution_victims_at_exact_80_pct_prune() {
        let mut profiles = Vec::new();

        // 80 intrinsically pure tests with no shared-state reads/writes
        for i in 0..80 {
            profiles.push(TestRiskProfile {
                test_id: format!("pure_{i:02}"),
                risk: RiskVector::default(),
                avg_cost_ms: 10.0,
                ..Default::default()
            });
        }

        // 10 tests with concurrency / nondeterminism
        for i in 0..10 {
            profiles.push(TestRiskProfile {
                test_id: format!("conc_{i:02}"),
                risk: RiskVector {
                    threads: 2,
                    ..Default::default()
                },
                avg_cost_ms: 50.0,
                ..Default::default()
            });
        }

        // 5 tests that write static fields
        for i in 0..5 {
            let mut written = BTreeSet::new();
            written.insert(format!("GlobalConfig::FLAG_{i}"));
            profiles.push(TestRiskProfile {
                test_id: format!("writer_{i:02}"),
                risk: RiskVector {
                    static_writes: 1,
                    ..Default::default()
                },
                avg_cost_ms: 15.0,
                static_written_keys: written,
                ..Default::default()
            });
        }

        // 5 pure-looking victim tests that ONLY read the static fields written above
        for i in 0..5 {
            let mut read = BTreeSet::new();
            read.insert(format!("GlobalConfig::FLAG_{i}"));
            profiles.push(TestRiskProfile {
                test_id: format!("victim_{i:02}"),
                risk: RiskVector {
                    static_reads: 1,
                    ..Default::default()
                },
                avg_cost_ms: 12.0,
                static_read_keys: read,
                ..Default::default()
            });
        }

        let report = prune_pure_tests(&profiles);
        assert_eq!(report.total_tests, 100);
        assert_eq!(report.pruned_pure_tests.len(), 80);
        assert!((report.prune_ratio - 0.80).abs() < 1e-12);
        assert_eq!(report.retained_for_concurrency.len(), 10);
        assert_eq!(report.retained_for_order_pollution.len(), 10);
        assert_eq!(report.pollution_edges.len(), 5);

        for i in 0..5 {
            let victim_id = format!("victim_{i:02}");
            assert!(
                report.retained_for_order_pollution.contains(&victim_id),
                "{victim_id} must NOT be pruned"
            );
            assert!(!report.pruned_pure_tests.contains(&victim_id));
        }

        // File-level bipartite pollution edge and risk_score / eligible_arms checks
        let file_writer = TestRiskProfile {
            test_id: "fw".to_string(),
            risk: RiskVector {
                file_writes: 1,
                ..Default::default()
            },
            file_written_paths: BTreeSet::from(["/tmp/shared.db".to_string()]),
            ..Default::default()
        };
        let file_reader = TestRiskProfile {
            test_id: "fr".to_string(),
            risk: RiskVector {
                file_reads: 1,
                ..Default::default()
            },
            file_read_paths: BTreeSet::from(["/tmp/shared.db".to_string()]),
            ..Default::default()
        };
        let file_report = prune_pure_tests(&[file_writer.clone(), file_reader.clone()]);
        assert_eq!(file_report.pruned_pure_tests.len(), 0);
        assert_eq!(file_report.pollution_edges.len(), 1);
        assert_eq!(file_report.pollution_edges[0].resource_kind, "file");
        assert!(file_writer.risk.risk_score() > file_reader.risk.risk_score());
        assert_eq!(
            ThompsonBanditAllocator::eligible_arms_for_profile(&file_reader, true),
            vec![ProbeArm::TuscanOrder]
        );

        let unknown_set = BTreeSet::from(["pure_unk".to_string()]);
        let mixed_profiles = vec![
            TestRiskProfile {
                test_id: "pure_known".to_string(),
                ..Default::default()
            },
            TestRiskProfile {
                test_id: "pure_unk".to_string(),
                ..Default::default()
            },
        ];
        let mut excl_report = prune_pure_tests_excluding_unknown(&mixed_profiles, &unknown_set);
        assert_eq!(excl_report.total_tests, 2);
        assert_eq!(excl_report.pruned_pure_tests, vec!["pure_known".to_string()]);
        assert!((excl_report.prune_ratio - 0.5).abs() < 1e-12);

        excl_report.pruned_pure_tests.clear();
        excl_report.recompute_prune_ratio();
        assert!((excl_report.prune_ratio - 0.0).abs() < 1e-12);
    }

    #[test]
    fn phase2_thompson_bandit_is_bit_identical_for_same_seed() {
        let mut a = ThompsonBanditAllocator::new(0xDEAD_BEEF_CAFE_BABE);
        let mut b = ThompsonBanditAllocator::new(0xDEAD_BEEF_CAFE_BABE);

        let eligible = &ProbeArm::ALL;
        let mut seq_a = Vec::with_capacity(50);
        let mut seq_b = Vec::with_capacity(50);

        for i in 0..50 {
            let arm_a = a.select_arm(eligible).unwrap();
            let arm_b = b.select_arm(eligible).unwrap();
            assert_eq!(arm_a, arm_b, "mismatch at pull {i}");
            seq_a.push(arm_a);
            seq_b.push(arm_b);

            let hit = i % 7 == 0;
            a.record_outcome(arm_a, hit, 120.0);
            b.record_outcome(arm_b, hit, 120.0);
        }
        assert_eq!(seq_a, seq_b);
        assert_eq!(a.arm_stats(), b.arm_stats());
    }

    #[test]
    fn phase2_cost_normalization_favors_cheaper_arm_on_equal_reward() {
        let mut costs = BTreeMap::new();
        costs.insert(ProbeArm::NonDexShuffle, 10.0);
        costs.insert(ProbeArm::SyncPRaceWitness, 1000.0);

        let mut alloc = ThompsonBanditAllocator::with_initial_costs(1337, &costs);
        let eligible = [ProbeArm::NonDexShuffle, ProbeArm::SyncPRaceWitness];
        let plan = alloc.allocate_budget(200, &eligible);

        let cheap_count = plan
            .iter()
            .filter(|&&arm| arm == ProbeArm::NonDexShuffle)
            .count();
        let expensive_count = plan
            .iter()
            .filter(|&&arm| arm == ProbeArm::SyncPRaceWitness)
            .count();

        assert!(
            cheap_count > expensive_count * 3,
            "expected cheaper arm to win decisively: cheap={cheap_count}, expensive={expensive_count}"
        );
    }

    #[test]
    fn phase2_learning_converges_to_higher_hit_rate_arm() {
        let mut costs = BTreeMap::new();
        costs.insert(ProbeArm::PosSchedule, 100.0);
        costs.insert(ProbeArm::SurgicalSchedule, 100.0);

        let mut alloc = ThompsonBanditAllocator::with_initial_costs(4242, &costs);
        let eligible = [ProbeArm::PosSchedule, ProbeArm::SurgicalSchedule];

        // Train SurgicalSchedule with 80% hit rate vs PosSchedule with 5% hit rate
        for i in 0..40 {
            alloc.record_outcome(ProbeArm::SurgicalSchedule, i % 5 != 0, 100.0);
            alloc.record_outcome(ProbeArm::PosSchedule, i % 20 == 0, 100.0);
        }

        let plan = alloc.allocate_budget(100, &eligible);
        let surgical_pulls = plan
            .iter()
            .filter(|&&a| a == ProbeArm::SurgicalSchedule)
            .count();
        assert!(
            surgical_pulls >= 85,
            "expected SurgicalSchedule to dominate allocation, got {surgical_pulls}/100"
        );
    }

    #[test]
    fn phase3_quarantine_gate_enforces_all_zero_fp_gates_and_ranks_report() {
        // 1. Valid candidate backed by store evidence passes every gate
        let valid_high = make_passing_candidate("test_high", 9.5);
        let valid_low = make_passing_candidate("test_low", 4.0);
        let ev = evidence_for(&[&valid_high, &valid_low]);
        let decision = evaluate_quarantine_gate(&valid_high, &ev);
        assert!(decision.admitted, "{:?}", decision.gates);
        assert_eq!(decision.gates.len(), 6);
        assert!(decision.gates.iter().all(|g| g.passed));
        assert_eq!(decision.reject_reason, None);

        // 2. Failing each gate individually rejects with the exact gate name
        let mut bad_purity = make_passing_candidate("bad_purity", 5.0);
        bad_purity.outcomes.harness_error = 1;
        let d_purity = evaluate_quarantine_gate(&bad_purity, &evidence_for(&[&bad_purity]));
        assert!(!d_purity.admitted);
        assert_eq!(failed_gates(&d_purity), vec!["outcome_class_purity"]);

        // Zero passes is not a flake (a deterministic failure), nor is a target_not_reached run.
        let mut no_pass = make_passing_candidate("no_pass", 5.0);
        no_pass.outcomes.target_pass = 0;
        let d_no_pass = evaluate_quarantine_gate(&no_pass, &evidence_for(&[&no_pass]));
        assert_eq!(failed_gates(&d_no_pass), vec!["outcome_class_purity"]);
        let mut not_reached = make_passing_candidate("not_reached", 5.0);
        not_reached.outcomes.target_not_reached = 1;
        let d_nr = evaluate_quarantine_gate(&not_reached, &evidence_for(&[&not_reached]));
        assert_eq!(failed_gates(&d_nr), vec!["outcome_class_purity"]);

        let mut bad_twin = make_passing_candidate("bad_twin", 5.0);
        bad_twin.pass_twin_hash = bad_twin.fail_twin_hash.clone();
        let d_twin = evaluate_quarantine_gate(&bad_twin, &evidence_for(&[&bad_twin]));
        assert!(!d_twin.admitted);
        assert_eq!(failed_gates(&d_twin), vec!["counterfactual_twin_proof"]);

        let mut bad_witness = make_passing_candidate("bad_witness", 5.0);
        bad_witness.minimal_witness = Some("   ".to_string());
        let d_witness = evaluate_quarantine_gate(&bad_witness, &evidence_for(&[&bad_witness]));
        assert!(!d_witness.admitted);
        assert_eq!(failed_gates(&d_witness), vec!["minimal_witness_present"]);

        let mut bad_replay = make_passing_candidate("bad_replay", 5.0);
        bad_replay.replay_verified = false;
        let d_replay = evaluate_quarantine_gate(&bad_replay, &evidence_for(&[&bad_replay]));
        assert!(!d_replay.admitted);
        assert_eq!(failed_gates(&d_replay), vec!["reproducible_event_hash"]);

        // A replay whose hash differs from the fail twin is not a reproduction.
        let mut drift = make_passing_candidate("drift", 5.0);
        drift.reproducible_event_hash = Some("hash-other".to_string());
        let d_drift = evaluate_quarantine_gate(&drift, &evidence_for(&[&drift]));
        assert_eq!(failed_gates(&d_drift), vec!["reproducible_event_hash"]);

        let mut bad_culprit = make_passing_candidate("bad_culprit", 5.0);
        bad_culprit.culprit_loc = None;
        let d_culprit = evaluate_quarantine_gate(&bad_culprit, &evidence_for(&[&bad_culprit]));
        assert!(!d_culprit.admitted);
        assert_eq!(failed_gates(&d_culprit), vec!["structured_culprit_attribution"]);

        // Claims that disagree with the store are rejected as no_run_evidence.
        let lying = make_passing_candidate("lying", 5.0);
        let mut ev_lying = evidence_for(&[&lying]);
        ev_lying.get_mut("lying-fail").unwrap().event_hash = "sha256:real".to_string();
        let d_lying = evaluate_quarantine_gate(&lying, &ev_lying);
        assert_eq!(failed_gates(&d_lying), vec!["run_evidence"]);
        assert_eq!(d_lying.reject_reason.as_deref(), Some("no_run_evidence"));
        let mut ev_wrong_target = evidence_for(&[&lying]);
        ev_wrong_target.get_mut("lying-pass").unwrap().target = "com.other.Test".to_string();
        assert_eq!(
            failed_gates(&evaluate_quarantine_gate(&lying, &ev_wrong_target)),
            vec!["run_evidence"]
        );
        let mut ev_pass_is_fail = evidence_for(&[&lying]);
        ev_pass_is_fail.get_mut("lying-pass").unwrap().outcome = OutcomeClass::TargetFailure;
        assert_eq!(
            failed_gates(&evaluate_quarantine_gate(&lying, &ev_pass_is_fail)),
            vec!["run_evidence"]
        );

        // 3. Ranked report sorts admitted descending by severity_score, partitions rejected,
        // and roundtrips cleanly via serde_json.
        let mut ev_all = evidence_for(&[&valid_low, &valid_high, &bad_culprit, &bad_purity]);
        ev_all.extend(ev);
        let report = build_verified_proof_report(
            vec![valid_low, bad_culprit, valid_high, bad_purity],
            PruneReport::default(),
            &ev_all,
        );
        assert_eq!(report.schema_version, PROOF_REPORT_SCHEMA_VERSION);
        assert_eq!(
            report
                .admitted_flakes
                .iter()
                .map(|c| c.test_id.as_str())
                .collect::<Vec<_>>(),
            vec!["test_high", "test_low"]
        );
        assert_eq!(
            report
                .rejected_candidates
                .iter()
                .map(|d| d.test_id.as_str())
                .collect::<Vec<_>>(),
            vec!["bad_culprit", "bad_purity"]
        );

        let json = serde_json::to_string(&report).unwrap();
        let parsed: UnleashProofReport = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, report);
    }

    /// A4:U03 regression: the hand-written candidate that used to be admitted as a proven
    /// flake (no passes, five target_not_reached runs, arbitrary twin strings, no run ids).
    #[test]
    fn phase3_hand_written_candidate_without_run_evidence_is_rejected() {
        let raw = r#"[{
            "testId": "com.acme.DoesNotExist#nope",
            "arm": "pos_schedule",
            "axis": "thread_or_async_schedule_race",
            "outcomes": {"targetPass": 0, "targetFailure": 1, "instrumentationAbort": 0,
                         "environmentFailure": 0, "harnessError": 0, "targetNotReached": 5},
            "hasCounterfactualTwinProof": true,
            "passTwinHash": "a",
            "failTwinHash": "b",
            "minimalWitness": "w",
            "reproducibleEventHash": "b",
            "replayVerified": true,
            "culpritLoc": "X.java:1",
            "severityScore": 9.0
        }]"#;
        let cands: Vec<FlakeCandidate> = serde_json::from_str(raw).unwrap();
        let no_runs: BTreeMap<String, RunEvidence> = BTreeMap::new();
        let d = evaluate_quarantine_gate(&cands[0], &no_runs);
        assert!(!d.admitted);
        assert_eq!(d.reject_reason.as_deref(), Some("no_run_evidence"));
        assert_eq!(
            failed_gates(&d),
            vec!["outcome_class_purity", "counterfactual_twin_proof", "run_evidence"]
        );

        // Even with clean outcome counts and run ids, ids absent from the store are rejected.
        let mut forged = cands[0].clone();
        forged.outcomes.target_pass = 3;
        forged.outcomes.target_not_reached = 0;
        forged.pass_twin_run_id = Some("deadbeef00000001".to_string());
        forged.fail_twin_run_id = Some("deadbeef00000002".to_string());
        forged.replay_run_id = Some("deadbeef00000003".to_string());
        let store_dir = tempdir().unwrap();
        let store = RunStore::new(store_dir.path().to_path_buf());
        let d2 = evaluate_quarantine_gate(&forged, &store);
        assert!(!d2.admitted);
        assert_eq!(failed_gates(&d2), vec!["run_evidence"]);
        assert!(d2.gates.last().unwrap().detail.starts_with("no_run_evidence"));

        let report = build_verified_proof_report(cands.clone(), PruneReport::default(), &store);
        assert!(report.admitted_flakes.is_empty());
        assert_eq!(report.rejected_candidates.len(), 1);

        // The store-less legacy entry point admits nothing either.
        let legacy = build_ranked_proof_report(vec![forged], PruneReport::default());
        assert!(legacy.admitted_flakes.is_empty());
        assert_eq!(
            legacy.rejected_candidates[0].reject_reason.as_deref(),
            Some("no_run_evidence")
        );
    }

    #[test]
    fn uh01_quarantine_gate_rejects_cross_module_pass_fail_evidence() {
        let mut cand = make_passing_candidate("com.acme.SharedTest#flaky", 9.0);
        cand.module = Some("mod-b".to_string());
        let mut ev = evidence_for(&[&cand]);
        // Pass twin belongs to mod-a while fail/replay belong to mod-b.
        ev.get_mut("com.acme.SharedTest#flaky-pass")
            .unwrap()
            .module = Some("mod-a".to_string());
        let d_mod = evaluate_quarantine_gate(&cand, &ev);
        assert!(!d_mod.admitted);
        assert_eq!(failed_gates(&d_mod), vec!["run_evidence"]);
        assert_eq!(d_mod.reject_reason.as_deref(), Some("no_run_evidence"));

        // Store-backed evidence with distinct inputsHash across modules must also be rejected.
        let mut ev_hash = evidence_for(&[&cand]);
        for e in ev_hash.values_mut() {
            e.module = None;
        }
        ev_hash
            .get_mut("com.acme.SharedTest#flaky-fail")
            .unwrap()
            .inputs_hash = Some("sha256:mod-b".to_string());
        ev_hash
            .get_mut("com.acme.SharedTest#flaky-replay")
            .unwrap()
            .inputs_hash = Some("sha256:mod-b".to_string());
        ev_hash
            .get_mut("com.acme.SharedTest#flaky-pass")
            .unwrap()
            .inputs_hash = Some("sha256:mod-a".to_string());
        let d_hash = evaluate_quarantine_gate(&cand, &ev_hash);
        assert!(!d_hash.admitted);
        assert_eq!(failed_gates(&d_hash), vec!["run_evidence"]);
    }

    #[test]
    fn j_stat_07_quarantine_gate_rejects_step_budget_exhausted_with_diagnostic() {
        let mut cand = make_passing_candidate("exhausted_cand", 9.0);
        cand.outcomes.step_budget_exhausted = 2;
        let ev = evidence_for(&[&cand]);
        let d = evaluate_quarantine_gate(&cand, &ev);
        assert!(!d.admitted);
        assert_eq!(failed_gates(&d), vec!["outcome_class_purity"]);
        assert_eq!(d.reject_reason.as_deref(), Some("outcome_class_purity"));
        let purity_gate = d
            .gates
            .iter()
            .find(|g| g.gate_name == "outcome_class_purity")
            .unwrap();
        assert!(
            purity_gate.detail.contains("step_budget_exhausted=2"),
            "detail={}",
            purity_gate.detail
        );
    }

    #[test]
    fn j_stat_06_quarantine_gate_requires_per_method_pass_evidence_for_class_level_pass_twin() {
        let cand = make_passing_candidate("com.acme.Suite#flakyMethod", 8.5);

        // 1. Class-level pass twin without passed_tests must be rejected.
        let mut ev_missing = evidence_for(&[&cand]);
        ev_missing
            .get_mut("com.acme.Suite#flakyMethod-pass")
            .unwrap()
            .target = "com.acme.Suite".to_string();
        let d_missing = evaluate_quarantine_gate(&cand, &ev_missing);
        assert!(!d_missing.admitted);
        assert_eq!(failed_gates(&d_missing), vec!["run_evidence"]);
        assert_eq!(d_missing.reject_reason.as_deref(), Some("no_run_evidence"));

        // 2. Class-level pass twin recording only a sibling method must be rejected.
        let mut ev_sibling = ev_missing.clone();
        ev_sibling
            .get_mut("com.acme.Suite#flakyMethod-pass")
            .unwrap()
            .passed_tests
            .insert("com.acme.Suite#otherMethod".to_string());
        let d_sibling = evaluate_quarantine_gate(&cand, &ev_sibling);
        assert!(!d_sibling.admitted);
        assert_eq!(failed_gates(&d_sibling), vec!["run_evidence"]);

        // 3. Class-level pass twin explicitly recording flakyMethod passing is admitted.
        let mut ev_ok = ev_sibling;
        ev_ok
            .get_mut("com.acme.Suite#flakyMethod-pass")
            .unwrap()
            .passed_tests
            .insert("com.acme.Suite#flakyMethod".to_string());
        let d_ok = evaluate_quarantine_gate(&cand, &ev_ok);
        assert!(d_ok.admitted, "{:?}", d_ok.gates);

        // 4. Real RunStore: class-level pass twin with ASSERTION_ENTRY for flakyMethod vs omitted.
        use crate::schema::{
            CanonicalEvent, EventKind, PerturbationConfig, RunRecord, RunStatus, RuntimeKind,
            StrategyKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
        };
        let store_dir = tempdir().unwrap();
        let store = RunStore::new(store_dir.path().to_path_buf());
        let assertion_line = |step: u64, res: &str, detail: &str| -> String {
            let ev = CanonicalEvent {
                step,
                t: step,
                tid: "T0".to_string(),
                kind: EventKind::Step,
                op: "ASSERTION_ENTRY".to_string(),
                loc: String::new(),
                res: res.to_string(),
                detail: detail.to_string(),
            };
            format!("{}\n", serde_json::to_string(&ev).unwrap())
        };
        let write_run = |run_id: &str,
                         target: &str,
                         status: RunStatus,
                         hash: &str,
                         events_jsonl: &str| {
            let dir = store.root().join(run_id);
            fs::create_dir_all(&dir).unwrap();
            let rec = RunRecord {
                format_version: 1,
                run_id: run_id.to_string(),
                runtime: RuntimeKind::Jvm,
                runtime_version: "21".to_string(),
                target: target.to_string(),
                command: vec!["java".to_string()],
                inputs_hash: String::new(),
                strategy: StrategyKind::Pct,
                seed: 7,
                depth: 3,
                max_steps: 1000,
                timeout_virtual_ns: 30_000_000_000,
                parent_run_id: None,
                fork_from_step: None,
                status,
                exit_code: 0,
                steps: 10,
                virtual_time_ns: 0,
                event_count: 1,
                event_hash: hash.to_string(),
                failure: None,
                started_at_utc: "2026-01-01T00:00:00Z".to_string(),
                duration_ms: 5,
                detect_external_io: false,
                fail_on_external_io: false,
                fault_inject: Vec::new(),
                granularity: "full".to_string(),
                virtual_cpus: DEFAULT_VIRTUAL_CPUS,
                timezone: DEFAULT_TIMEZONE.to_string(),
                locale: DEFAULT_LOCALE.to_string(),
                replayable: Some(true),
                unmanaged_threads_observed: None,
                unmanaged_thread_names: None,
                target_reached: None,
                target_name: None,
                target_entry: None,
                assertion_entry: None,
                causal_boundary_reached: None,
                valid_completion: None,
                first_blocker: None,
                fault_telemetry: None,
                perturbation_induced: None,
                perturbation_kind: None,
                signature_matched: None,
                matched_signature: None,
                perturbations: PerturbationConfig::default(),
            };
            store.write_run_record(&dir, &rec).unwrap();
            fs::write(dir.join("events.jsonl"), events_jsonl).unwrap();
        };
        let mut store_cand = make_passing_candidate("com.acme.Suite#flakyMethod", 8.5);
        store_cand.fail_twin_run_id = Some("runfail000000001".to_string());
        store_cand.replay_run_id = Some("runrepl000000001".to_string());
        store_cand.pass_twin_run_id = Some("runpass000000001".to_string());
        write_run(
            "runfail000000001",
            "com.acme.Suite#flakyMethod",
            RunStatus::Fail,
            "hash-fail-bbb",
            &assertion_line(0, "com.acme.Suite#flakyMethod", "AssertionError"),
        );
        write_run(
            "runrepl000000001",
            "com.acme.Suite#flakyMethod",
            RunStatus::Fail,
            "hash-fail-bbb",
            &assertion_line(0, "com.acme.Suite#flakyMethod", "AssertionError"),
        );
        // Pass run targets the class without ASSERTION_ENTRY for flakyMethod -> rejected.
        write_run(
            "runpass000000001",
            "com.acme.Suite",
            RunStatus::Pass,
            "hash-pass-aaa",
            &assertion_line(0, "com.acme.Suite#otherMethod", ""),
        );
        let d_store_bad = evaluate_quarantine_gate(&store_cand, &store);
        assert!(!d_store_bad.admitted);
        assert_eq!(failed_gates(&d_store_bad), vec!["run_evidence"]);

        // With ASSERTION_ENTRY recording flakyMethod passing -> admitted.
        let mut pass_events = assertion_line(0, "com.acme.Suite#otherMethod", "");
        pass_events.push_str(&assertion_line(1, "com.acme.Suite#flakyMethod", ""));
        write_run(
            "runpass000000001",
            "com.acme.Suite",
            RunStatus::Pass,
            "hash-pass-aaa",
            &pass_events,
        );
        let d_store_ok = evaluate_quarantine_gate(&store_cand, &store);
        assert!(d_store_ok.admitted, "{:?}", d_store_ok.gates);
    }

    #[test]
    fn k_stat_06_quarantine_gate_requires_per_method_fail_evidence_and_rejects_contradictions() {
        let cand = make_passing_candidate("com.acme.Suite#healthy", 8.5);

        // 1. Class-level fail twin where sibling `Suite#broken` failed and `Suite#healthy` passed
        //    must NEVER quarantine `Suite#healthy`.
        let mut ev_sibling_fail = evidence_for(&[&cand]);
        {
            let fail_ev = ev_sibling_fail
                .get_mut("com.acme.Suite#healthy-fail")
                .unwrap();
            fail_ev.target = "com.acme.Suite".to_string();
            fail_ev.failed_tests.insert("com.acme.Suite#broken".to_string());
            fail_ev.passed_tests.insert("com.acme.Suite#healthy".to_string());
        }
        let d_sibling_fail = evaluate_quarantine_gate(&cand, &ev_sibling_fail);
        assert!(!d_sibling_fail.admitted);
        assert_eq!(failed_gates(&d_sibling_fail), vec!["run_evidence"]);
        assert_eq!(d_sibling_fail.reject_reason.as_deref(), Some("no_run_evidence"));

        // 2. Class-level fail twin without any failed_tests entry for `Suite#healthy` must reject.
        let mut ev_empty_fail = evidence_for(&[&cand]);
        ev_empty_fail
            .get_mut("com.acme.Suite#healthy-fail")
            .unwrap()
            .target = "com.acme.Suite".to_string();
        let d_empty_fail = evaluate_quarantine_gate(&cand, &ev_empty_fail);
        assert!(!d_empty_fail.admitted);
        assert_eq!(failed_gates(&d_empty_fail), vec!["run_evidence"]);

        // 3. Class-level replay where only sibling failed (or lacking per-method failure) must reject.
        let mut ev_sibling_replay = evidence_for(&[&cand]);
        {
            let replay_ev = ev_sibling_replay
                .get_mut("com.acme.Suite#healthy-replay")
                .unwrap();
            replay_ev.target = "com.acme.Suite".to_string();
            replay_ev.failed_tests.insert("com.acme.Suite#broken".to_string());
        }
        let d_sibling_replay = evaluate_quarantine_gate(&cand, &ev_sibling_replay);
        assert!(!d_sibling_replay.admitted);
        assert_eq!(failed_gates(&d_sibling_replay), vec!["run_evidence"]);

        // 4. Contradictory pass twin recording candidate in failed_tests must reject.
        let mut ev_pass_failed = evidence_for(&[&cand]);
        ev_pass_failed
            .get_mut("com.acme.Suite#healthy-pass")
            .unwrap()
            .failed_tests
            .insert("com.acme.Suite#healthy".to_string());
        let d_pass_failed = evaluate_quarantine_gate(&cand, &ev_pass_failed);
        assert!(!d_pass_failed.admitted);
        assert_eq!(failed_gates(&d_pass_failed), vec!["run_evidence"]);

        // 5. Real RunStore: class-level fail/replay runs with broken ASSERTION_ENTRY + healthy passing
        //    must reject `Suite#healthy` and only admit `Suite#broken`.
        use crate::schema::{
            CanonicalEvent, EventKind, PerturbationConfig, RunRecord, RunStatus, RuntimeKind,
            StrategyKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
        };
        let store_dir = tempdir().unwrap();
        let store = RunStore::new(store_dir.path().to_path_buf());
        let assertion_line = |step: u64, res: &str, detail: &str| -> String {
            let ev = CanonicalEvent {
                step,
                t: step,
                tid: "T0".to_string(),
                kind: EventKind::Step,
                op: "ASSERTION_ENTRY".to_string(),
                loc: String::new(),
                res: res.to_string(),
                detail: detail.to_string(),
            };
            format!("{}\n", serde_json::to_string(&ev).unwrap())
        };
        let write_run = |run_id: &str, target: &str, status: RunStatus, hash: &str, events_jsonl: &str| {
            let dir = store.root().join(run_id);
            fs::create_dir_all(&dir).unwrap();
            let rec = RunRecord {
                format_version: 1,
                run_id: run_id.to_string(),
                runtime: RuntimeKind::Jvm,
                runtime_version: "21".to_string(),
                target: target.to_string(),
                command: vec!["java".to_string()],
                inputs_hash: String::new(),
                strategy: StrategyKind::Pct,
                seed: 7,
                depth: 3,
                max_steps: 1000,
                timeout_virtual_ns: 30_000_000_000,
                parent_run_id: None,
                fork_from_step: None,
                status,
                exit_code: 0,
                steps: 10,
                virtual_time_ns: 0,
                event_count: 1,
                event_hash: hash.to_string(),
                failure: None,
                started_at_utc: "2026-01-01T00:00:00Z".to_string(),
                duration_ms: 5,
                detect_external_io: false,
                fail_on_external_io: false,
                fault_inject: Vec::new(),
                granularity: "full".to_string(),
                virtual_cpus: DEFAULT_VIRTUAL_CPUS,
                timezone: DEFAULT_TIMEZONE.to_string(),
                locale: DEFAULT_LOCALE.to_string(),
                replayable: Some(true),
                unmanaged_threads_observed: None,
                unmanaged_thread_names: None,
                target_reached: None,
                target_name: None,
                target_entry: None,
                assertion_entry: None,
                causal_boundary_reached: None,
                valid_completion: None,
                first_blocker: None,
                fault_telemetry: None,
                perturbation_induced: None,
                perturbation_kind: None,
                signature_matched: None,
                matched_signature: None,
                perturbations: PerturbationConfig::default(),
            };
            store.write_run_record(&dir, &rec).unwrap();
            fs::write(dir.join("events.jsonl"), events_jsonl).unwrap();
        };

        let mut fail_events = assertion_line(0, "com.acme.Suite#healthy", "");
        fail_events.push_str(&assertion_line(1, "com.acme.Suite#broken", "AssertionError"));
        let mut pass_events = assertion_line(0, "com.acme.Suite#healthy", "");
        pass_events.push_str(&assertion_line(1, "com.acme.Suite#broken", ""));
        write_run("runfail_cls", "com.acme.Suite", RunStatus::Fail, "hash-fail-bbb", &fail_events);
        write_run("runrepl_cls", "com.acme.Suite", RunStatus::Fail, "hash-fail-bbb", &fail_events);
        write_run("runpass_cls", "com.acme.Suite", RunStatus::Pass, "hash-pass-aaa", &pass_events);

        let mut healthy_cand = make_passing_candidate("com.acme.Suite#healthy", 8.5);
        healthy_cand.fail_twin_run_id = Some("runfail_cls".to_string());
        healthy_cand.replay_run_id = Some("runrepl_cls".to_string());
        healthy_cand.pass_twin_run_id = Some("runpass_cls".to_string());
        let d_healthy = evaluate_quarantine_gate(&healthy_cand, &store);
        assert!(!d_healthy.admitted);
        assert_eq!(failed_gates(&d_healthy), vec!["run_evidence"]);

        let mut broken_cand = make_passing_candidate("com.acme.Suite#broken", 8.5);
        broken_cand.fail_twin_run_id = Some("runfail_cls".to_string());
        broken_cand.replay_run_id = Some("runrepl_cls".to_string());
        broken_cand.pass_twin_run_id = Some("runpass_cls".to_string());
        let d_broken = evaluate_quarantine_gate(&broken_cand, &store);
        assert!(d_broken.admitted, "{:?}", d_broken.gates);
    }

    #[test]
    fn k_stat_10_prune_pure_tests_never_prunes_profile_with_risk_unknown_or_written_keys() {
        let unknown_profile = TestRiskProfile {
            test_id: "com.acme.UncertainArrayTest".to_string(),
            risk_unknown: true,
            ..Default::default()
        };
        let key_only_writer = TestRiskProfile {
            test_id: "com.acme.StaticArrayKeyWriter".to_string(),
            static_written_keys: BTreeSet::from(["com.acme.State.values".to_string()]),
            ..Default::default()
        };
        let pure_profile = TestRiskProfile {
            test_id: "com.acme.TrulyPureTest".to_string(),
            ..Default::default()
        };

        let report = prune_pure_tests(&[
            unknown_profile.clone(),
            key_only_writer,
            pure_profile,
        ]);
        assert_eq!(
            report.pruned_pure_tests,
            vec!["com.acme.TrulyPureTest".to_string()]
        );
        assert!(report
            .retained_for_order_pollution
            .contains(&"com.acme.StaticArrayKeyWriter".to_string()));
        assert!(!report
            .pruned_pure_tests
            .contains(&"com.acme.UncertainArrayTest".to_string()));
        assert!(
            ThompsonBanditAllocator::eligible_arms_for_profile(&unknown_profile, false)
                .contains(&ProbeArm::TuscanOrder)
        );
    }

    #[test]
    fn j_stat_09_gradle_and_bazel_scanners_handle_multibyte_utf8_without_panicking() {
        let gradle = r#"
// Comment with café and 🚀
rootProject.name = "café-app"
val note = "naïve-impl"
include(":core", ":app-café")
include(":extra")
"#;
        assert_eq!(
            parse_gradle_includes(gradle),
            vec![":core", ":app-café", ":extra"]
        );

        let bazel = r#"
# Comment with café and 日本語
BANNER = "café ☕"
java_test(
    # inner café comment
    tags = ["café"],
    name = "café_race_test",
    srcs = ["CaféTest.java"],
)
kt_jvm_test(
    doc = "über",
    name = "kt_utf8_test",
)
py_test(
    name = "py_café_test",
)
"#;
        assert_eq!(
            parse_bazel_test_targets(bazel),
            vec![
                ("café_race_test".to_string(), "jvm"),
                ("kt_utf8_test".to_string(), "jvm"),
                ("py_café_test".to_string(), "python"),
            ]
        );

        let dir = tempdir().unwrap();
        write_file(dir.path(), "settings.gradle.kts", gradle);
        write_file(dir.path(), "core/build.gradle.kts", "plugins { java }");
        write_file(dir.path(), "app-café/build.gradle.kts", "plugins { java }");
        write_file(dir.path(), "extra/build.gradle.kts", "plugins { java }");
        write_file(dir.path(), "MODULE.bazel", "module(name = \"café\")");
        write_file(dir.path(), "pkg/BUILD.bazel", bazel);
        let manifest = discover_project(dir.path()).unwrap();
        let tasks: Vec<&str> = manifest
            .suites
            .iter()
            .map(|s| s.task_or_target.as_str())
            .collect();
        assert!(tasks.contains(&":core:test"), "tasks={tasks:?}");
        assert!(tasks.contains(&":app-café:test"), "tasks={tasks:?}");
        assert!(tasks.contains(&"//pkg:café_race_test"), "tasks={tasks:?}");
    }

    #[test]
    fn l_stat_04_quarantine_gate_aggregates_class_level_evidence_and_rejects_cross_class_attribution() {
        let cand_a = make_passing_candidate("p.A", 8.5);

        // 1. Multi-class fail twin (`p.A p.B`) where only `p.B#test` failed (even if `p.A#test` passed)
        //    must NEVER quarantine class-level candidate `p.A`.
        let mut ev_b_failed = evidence_for(&[&cand_a]);
        {
            let fail_ev = ev_b_failed.get_mut("p.A-fail").unwrap();
            fail_ev.target = "p.A p.B".to_string();
            fail_ev.failed_tests.insert("p.B#test".to_string());
            fail_ev.passed_tests.insert("p.A#test".to_string());
        }
        {
            let replay_ev = ev_b_failed.get_mut("p.A-replay").unwrap();
            replay_ev.target = "p.A p.B".to_string();
            replay_ev.failed_tests.insert("p.B#test".to_string());
        }
        {
            let pass_ev = ev_b_failed.get_mut("p.A-pass").unwrap();
            pass_ev.target = "p.A p.B".to_string();
            pass_ev.passed_tests.insert("p.A#test".to_string());
            pass_ev.passed_tests.insert("p.B#test".to_string());
        }
        let d_b_failed = evaluate_quarantine_gate(&cand_a, &ev_b_failed);
        assert!(!d_b_failed.admitted);
        assert_eq!(failed_gates(&d_b_failed), vec!["run_evidence"]);
        assert_eq!(d_b_failed.reject_reason.as_deref(), Some("no_run_evidence"));

        // 2. Multi-class replay (`p.A p.B`) where only `p.B#test` failed must reject `p.A`.
        let mut ev_b_replay = ev_b_failed.clone();
        {
            let fail_ev = ev_b_replay.get_mut("p.A-fail").unwrap();
            fail_ev.failed_tests.clear();
            fail_ev.failed_tests.insert("p.A#test".to_string());
        }
        let d_b_replay = evaluate_quarantine_gate(&cand_a, &ev_b_replay);
        assert!(!d_b_replay.admitted);
        assert_eq!(failed_gates(&d_b_replay), vec!["run_evidence"]);

        // 3. Multi-class pass twin (`p.A p.B`) that only recorded `p.B#test` passing (no `p.A`) must reject.
        let mut ev_missing_a_pass = ev_b_replay.clone();
        {
            let replay_ev = ev_missing_a_pass.get_mut("p.A-replay").unwrap();
            replay_ev.failed_tests.clear();
            replay_ev.failed_tests.insert("p.A#test".to_string());
        }
        {
            let pass_ev = ev_missing_a_pass.get_mut("p.A-pass").unwrap();
            pass_ev.passed_tests.clear();
            pass_ev.passed_tests.insert("p.B#test".to_string());
        }
        let d_missing_a_pass = evaluate_quarantine_gate(&cand_a, &ev_missing_a_pass);
        assert!(!d_missing_a_pass.admitted);
        assert_eq!(failed_gates(&d_missing_a_pass), vec!["run_evidence"]);

        // 4. Multi-class target (`p.A p.B`) with missing per-test results must reject `p.A`.
        let mut ev_multi_empty = evidence_for(&[&cand_a]);
        ev_multi_empty.get_mut("p.A-fail").unwrap().target = "p.A p.B".to_string();
        let d_multi_empty = evaluate_quarantine_gate(&cand_a, &ev_multi_empty);
        assert!(!d_multi_empty.admitted);
        assert_eq!(failed_gates(&d_multi_empty), vec!["run_evidence"]);

        let mut ev_multi_pass_empty = evidence_for(&[&cand_a]);
        ev_multi_pass_empty.get_mut("p.A-pass").unwrap().target = "p.A p.B".to_string();
        let d_multi_pass_empty = evaluate_quarantine_gate(&cand_a, &ev_multi_pass_empty);
        assert!(!d_multi_pass_empty.admitted);
        assert_eq!(failed_gates(&d_multi_pass_empty), vec!["run_evidence"]);

        // 5. Single-class target (`p.A`) with recorded passing tests only (no failure in `p.A`) must reject.
        let mut ev_single_pass_only = evidence_for(&[&cand_a]);
        ev_single_pass_only
            .get_mut("p.A-fail")
            .unwrap()
            .passed_tests
            .insert("p.A#ok".to_string());
        let d_single_pass_only = evaluate_quarantine_gate(&cand_a, &ev_single_pass_only);
        assert!(!d_single_pass_only.admitted);
        assert_eq!(failed_gates(&d_single_pass_only), vec!["run_evidence"]);

        // 6. Multi-class run (`p.A p.B`) where `p.A#flaky` failed (with `p.A#ok` passing) in fail/replay,
        //    and `p.A#flaky` passed (no `p.A` failures) in counterfactual pass twin -> ADMITTED.
        let mut ev_ok_multi = ev_missing_a_pass;
        {
            let fail_ev = ev_ok_multi.get_mut("p.A-fail").unwrap();
            fail_ev.passed_tests.insert("p.A#ok".to_string());
        }
        {
            let pass_ev = ev_ok_multi.get_mut("p.A-pass").unwrap();
            pass_ev.passed_tests.insert("p.A#test".to_string());
        }
        let d_ok_multi = evaluate_quarantine_gate(&cand_a, &ev_ok_multi);
        assert!(d_ok_multi.admitted, "{:?}", d_ok_multi.gates);

        // 7. Unambiguous single-class target (`p.A`) with missing per-test results -> ADMITTED.
        let ev_ok_single = evidence_for(&[&cand_a]);
        let d_ok_single = evaluate_quarantine_gate(&cand_a, &ev_ok_single);
        assert!(d_ok_single.admitted, "{:?}", d_ok_single.gates);
    }
}
