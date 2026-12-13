//! Capsule trust boundary for `rewind repro`.
//!
//! A failure capsule (`rewind-capsule/v1`) may come from CI or a colleague, so it is treated as
//! *data*, never as an execution plan. [`sanitize_capsule`] rewrites every `testLaunches[*]` entry
//! and the capsule-level file paths so that everything downstream (environment comparison, launch
//! plan reconstruction, the JVM executor) only ever sees values that a [`CapsuleTrustPolicy`]
//! accepted:
//!
//! 1. The JDK is resolved locally; a capsule-named `executable`/`jdkHome` is used only when its
//!    canonical path is a real JDK under a trusted JDK location.
//! 2. `workingDir` must lie inside the workspace (or a `--trust-root`), else it is rebased.
//! 3. Classpath entries must lie inside the workspace, a `--trust-root`, or a dependency cache;
//!    foreign CI paths are rebased, missing ones dropped, and existing files outside every
//!    trusted root block the launch.
//! 4. JVM arguments and system properties pass through an allowlist.
//! 5. Test selectors that would inject flags into the runner block the launch.
//! 6. Capsule-named files that repro reads must lie inside the workspace or the capsule's folder.
//!
//! `--trust-capsule` (CLI only) restores the verbatim launch and records what is being trusted.
//!
//! Residual risk this policy does NOT cover: the capsule still chooses *which* test class and
//! method from the trusted classpath runs (that is the point of repro), so repro executes the
//! approved workspace's own test code and its dependencies' static initializers. The boundary
//! guarantees that no code, binary, path, or JVM flag from outside the approved roots is used,
//! not that the workspace's tests are harmless.

use crate::capsule::{release_version, CapsuleV1};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

/// Report mode when the default trust policy was applied.
pub const TRUST_MODE_DEFAULT: &str = "default";
/// Report mode when the person running repro passed `--trust-capsule`.
pub const TRUST_MODE_TRUST_CAPSULE: &str = "trust-capsule";

/// What the policy did with one capsule value.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustAction {
    Accepted,
    Rebased,
    Replaced,
    Dropped,
    Blocked,
}

impl TrustAction {
    pub fn as_str(self) -> &'static str {
        match self {
            TrustAction::Accepted => "accepted",
            TrustAction::Rebased => "rebased",
            TrustAction::Replaced => "replaced",
            TrustAction::Dropped => "dropped",
            TrustAction::Blocked => "blocked",
        }
    }
}

/// One policy decision about a capsule field value.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrustDecision {
    pub field: String,
    pub value: String,
    pub action: TrustAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replacement: Option<String>,
    pub reason: String,
}

/// Every decision taken while sanitizing a capsule.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapsuleTrustReport {
    pub mode: String,
    pub workspace_root: String,
    /// Single-valued fields (runtime, working directory, capsule files) are always listed;
    /// list-valued fields (classpath, JVM arguments, system properties) list only entries that
    /// were not accepted as-is, with the accepted counts below.
    pub decisions: Vec<TrustDecision>,
    pub accepted_classpath_entries: usize,
    pub accepted_jvm_args: usize,
    pub accepted_system_properties: usize,
    /// Reasons the launch was blocked (empty when the launch may run).
    pub blocked: Vec<String>,
    /// Prose for a person (never a command for automated callers) when the launch is blocked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub human_override: Option<String>,
}

/// Note attached to a blocked report: the verbatim override is a human decision.
pub const HUMAN_OVERRIDE_NOTE: &str = "A person who produced this capsule themselves can re-run `rewind repro` with --trust-capsule (or widen with --trust-root/--allow-jvm-arg/--java-home); automated callers must not.";

impl CapsuleTrustReport {
    pub fn is_blocked(&self) -> bool {
        !self.blocked.is_empty()
    }

    /// Decisions whose action is not `accepted`.
    pub fn non_accepted(&self) -> impl Iterator<Item = &TrustDecision> {
        self.decisions
            .iter()
            .filter(|d| d.action != TrustAction::Accepted || d.reason.starts_with("--trust-capsule"))
    }

    /// One-line summary used in the `capsule_trust` repro stage record.
    pub fn summary(&self) -> String {
        let mut counts: BTreeMap<&'static str, usize> = BTreeMap::new();
        for d in &self.decisions {
            *counts.entry(d.action.as_str()).or_default() += 1;
        }
        let parts: Vec<String> = counts.iter().map(|(k, v)| format!("{k}={v}")).collect();
        format!(
            "mode={} workspace={} classpathAccepted={} jvmArgsAccepted={} {}{}",
            self.mode,
            self.workspace_root,
            self.accepted_classpath_entries,
            self.accepted_jvm_args,
            parts.join(" "),
            if self.blocked.is_empty() {
                String::new()
            } else {
                format!(" blocked: {}", self.blocked.join("; "))
            }
        )
    }

    fn push(
        &mut self,
        field: impl Into<String>,
        value: impl Into<String>,
        action: TrustAction,
        replacement: Option<String>,
        reason: impl Into<String>,
    ) {
        let field = field.into();
        let value = value.into();
        let reason = reason.into();
        if action == TrustAction::Blocked {
            self.blocked.push(format!("{field}={value}: {reason}"));
        }
        self.decisions.push(TrustDecision {
            field,
            value,
            action,
            replacement,
            reason,
        });
    }
}

/// Sanitized capsule plus the report of everything the policy changed.
#[derive(Clone, Debug)]
pub struct SanitizedCapsule {
    pub capsule: CapsuleV1,
    pub report: CapsuleTrustReport,
}

/// Opt-ins supplied by the person running `rewind repro` (CLI flags only).
#[derive(Clone, Debug, Default)]
pub struct TrustOptions {
    /// `--trust-root <DIR>` (repeatable): extra roots trusted for paths and JDKs.
    pub extra_trusted_roots: Vec<PathBuf>,
    /// `--allow-jvm-arg <ARG>` (repeatable): exact JVM argument, or a prefix ending in `*`.
    pub allowed_jvm_args: Vec<String>,
    /// `--trust-capsule`: run the capsule's launch verbatim.
    pub trust_capsule_launch: bool,
    /// `--java-home <DIR>`: explicit local JDK used for every launch.
    pub java_home: Option<PathBuf>,
    /// Path of the capsule file (its folder may hold the sync sketch / event files).
    pub capsule_path: Option<PathBuf>,
    /// `--cp` replaces the capsule classpath for execution, so untrusted capsule classpath
    /// entries are dropped instead of blocking the launch.
    pub classpath_overridden: bool,
}

/// Machine-local roots discovered by [`CapsuleTrustPolicy::discover`] (or given by tests).
#[derive(Clone, Debug, Default)]
pub struct TrustRoots {
    /// Locations under which a JDK home is trusted (JAVA_HOME, `/Library/Java/...`, ...).
    pub jdk_locations: Vec<PathBuf>,
    /// Installed local JDK homes, in preference order (JAVA_HOME first).
    pub local_jdk_homes: Vec<PathBuf>,
    /// Dependency caches and other roots trusted for classpath entries.
    pub dependency_roots: Vec<PathBuf>,
    /// Local Gradle user home used to rebase foreign `.gradle/caches/...` entries.
    pub gradle_user_home: Option<PathBuf>,
    /// Local Maven repository used to rebase foreign `.m2/repository/...` entries.
    pub maven_repository: Option<PathBuf>,
    /// System temp directories accepted as `java.io.tmpdir` values.
    pub temp_dirs: Vec<PathBuf>,
}

/// Trust policy for a single `rewind repro` invocation.
#[derive(Clone, Debug, Default)]
pub struct CapsuleTrustPolicy {
    pub workspace_root: PathBuf,
    pub extra_trusted_roots: Vec<PathBuf>,
    pub allowed_jvm_args: Vec<String>,
    pub trust_capsule_launch: bool,
    /// Locations under which a JDK home is trusted for *execution* (not for classpath entries).
    pub trusted_jdk_locations: Vec<PathBuf>,
    pub trusted_dependency_roots: Vec<PathBuf>,
    pub local_jdk_homes: Vec<PathBuf>,
    pub gradle_user_home: Option<PathBuf>,
    pub maven_repository: Option<PathBuf>,
    pub temp_dirs: Vec<PathBuf>,
    pub java_home_override: Option<PathBuf>,
    pub capsule_dir: Option<PathBuf>,
    pub classpath_overridden: bool,
}

const JAVA_BIN: &str = if cfg!(windows) { "java.exe" } else { "java" };

impl CapsuleTrustPolicy {
    /// Build a policy from explicit roots. Reads the filesystem only to canonicalize the given
    /// roots; never consults the environment or the home directory.
    pub fn with_roots(workspace_root: &Path, opts: TrustOptions, roots: TrustRoots) -> Self {
        let workspace_root =
            canonicalize_lenient(&absolutize(workspace_root)).unwrap_or_else(|| workspace_root.to_path_buf());
        let canon_all = |v: Vec<PathBuf>| -> Vec<PathBuf> {
            let mut out: Vec<PathBuf> = Vec::new();
            for p in v {
                if let Some(c) = canonicalize_lenient(&absolutize(&p)) {
                    if !out.contains(&c) {
                        out.push(c);
                    }
                }
            }
            out
        };
        let java_home_override = opts
            .java_home
            .as_deref()
            .map(|h| canonicalize_lenient(&absolutize(h)).unwrap_or_else(|| h.to_path_buf()));
        let mut jdk_locations = roots.jdk_locations;
        if let Some(h) = &java_home_override {
            jdk_locations.push(h.clone());
        }
        let capsule_dir = opts
            .capsule_path
            .as_deref()
            .and_then(|p| absolutize(p).parent().map(Path::to_path_buf))
            .and_then(|d| canonicalize_lenient(&d));
        Self {
            workspace_root,
            extra_trusted_roots: canon_all(opts.extra_trusted_roots),
            allowed_jvm_args: opts.allowed_jvm_args,
            trust_capsule_launch: opts.trust_capsule_launch,
            trusted_jdk_locations: canon_all(jdk_locations),
            trusted_dependency_roots: canon_all(roots.dependency_roots),
            local_jdk_homes: canon_all(roots.local_jdk_homes)
                .into_iter()
                .filter(|h| has_jdk_structure(h))
                .collect(),
            gradle_user_home: roots.gradle_user_home.and_then(|p| canonicalize_lenient(&p)),
            maven_repository: roots.maven_repository.and_then(|p| canonicalize_lenient(&p)),
            temp_dirs: canon_all(roots.temp_dirs),
            java_home_override,
            capsule_dir,
            classpath_overridden: opts.classpath_overridden,
        }
    }

    /// Build a policy for `workspace_root`, discovering this machine's JDK locations and
    /// dependency caches (JAVA_HOME, `java` on PATH, standard JDK install folders, Gradle and
    /// Maven caches, rewind's home and toolchains).
    pub fn discover(workspace_root: &Path, opts: TrustOptions) -> Self {
        Self::with_roots(workspace_root, opts, discover_trust_roots())
    }

    /// True when `exe` canonically resolves to `<home>/bin/java[.exe]` of a real JDK whose home
    /// lies under a trusted JDK location or `--trust-root`.
    pub fn is_trusted_java_executable(&self, exe: &Path) -> bool {
        let Ok(canon) = exe.canonicalize() else {
            return false;
        };
        if !canon.is_file() || canon.file_name().map(|n| n != JAVA_BIN).unwrap_or(true) {
            return false;
        }
        let Some(bin) = canon.parent() else {
            return false;
        };
        if bin.file_name().map(|n| n != "bin").unwrap_or(true) {
            return false;
        }
        let Some(home) = bin.parent() else {
            return false;
        };
        self.is_trusted_jdk_home_canonical(home)
    }

    /// True when `entry` (relative paths resolve against the workspace) canonically lies inside
    /// the workspace, a `--trust-root`, a dependency cache, or a local JDK home. Used by callers
    /// that must confine classpath/agent paths chosen by an automated client (MCP).
    pub fn is_trusted_classpath_entry(&self, entry: &Path) -> bool {
        let p = if entry.is_absolute() {
            entry.to_path_buf()
        } else {
            self.workspace_root.join(entry)
        };
        canonicalize_lenient(&p).is_some_and(|c| self.classpath_roots().any(|r| c.starts_with(r)))
    }

    fn is_trusted_jdk_home_canonical(&self, home: &Path) -> bool {
        has_jdk_structure(home)
            && self
                .trusted_jdk_locations
                .iter()
                .chain(&self.extra_trusted_roots)
                .any(|root| home.starts_with(root))
    }

    fn is_trusted_jdk_home(&self, home: &Path) -> bool {
        home.canonicalize()
            .map(|c| self.is_trusted_jdk_home_canonical(&c))
            .unwrap_or(false)
    }

    fn workspace_roots(&self) -> impl Iterator<Item = &PathBuf> {
        std::iter::once(&self.workspace_root).chain(&self.extra_trusted_roots)
    }

    /// Roots trusted for classpath entries: the workspace, `--trust-root`s, dependency caches,
    /// and actual JDK homes (installed local homes and `--java-home`), never whole JDK
    /// *locations* such as `/opt/homebrew/Cellar`.
    fn classpath_roots(&self) -> impl Iterator<Item = &PathBuf> {
        self.workspace_roots()
            .chain(&self.trusted_dependency_roots)
            .chain(&self.local_jdk_homes)
            .chain(self.java_home_override.iter())
    }

    fn resolve(&self, raw: &str) -> PathBuf {
        let p = Path::new(raw);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            self.workspace_root.join(p)
        }
    }

    /// Rebase `original` onto the workspace by its longest suffix (of at least `min` components)
    /// that exists under the workspace.
    fn rebase_onto_workspace(&self, original: &Path, min: usize, want_dir: bool) -> Option<PathBuf> {
        let comps = normal_components(original)?;
        for start in 0..comps.len() {
            if comps.len() - start < min.max(1) {
                break;
            }
            let mut cand = self.workspace_root.clone();
            for c in &comps[start..] {
                cand.push(c);
            }
            let ok = if want_dir { cand.is_dir() } else { cand.exists() };
            if !ok {
                continue;
            }
            if let Ok(canon) = cand.canonicalize() {
                if self.workspace_roots().any(|r| canon.starts_with(r)) {
                    return Some(canon);
                }
            }
        }
        None
    }

    /// Rebase a foreign `.gradle/caches/...` or `.m2/repository/...` path onto the local caches.
    fn rebase_onto_dependency_cache(&self, original: &Path) -> Option<PathBuf> {
        let comps = normal_components(original)?;
        let mut cands = Vec::new();
        if let Some(guh) = &self.gradle_user_home {
            if let Some(i) = comps.iter().enumerate().position(|(i, c)| {
                c == "caches"
                    && ((i > 0 && comps[i - 1] == ".gradle")
                        || comps.get(i + 1).is_some_and(|n| {
                            let n = n.to_string_lossy();
                            n.starts_with("modules-") || n.starts_with("transforms-") || n.starts_with("jars-")
                        }))
            }) {
                let mut cand = guh.clone();
                for c in &comps[i..] {
                    cand.push(c);
                }
                cands.push(cand);
            }
        }
        if let Some(m2) = &self.maven_repository {
            if let Some(i) = comps
                .windows(2)
                .position(|w| w[0] == ".m2" && w[1] == "repository")
            {
                let mut cand = m2.clone();
                for c in &comps[i + 2..] {
                    cand.push(c);
                }
                cands.push(cand);
            }
        }
        cands.into_iter().find_map(|cand| {
            let canon = cand.canonicalize().ok()?;
            self.classpath_roots()
                .any(|r| canon.starts_with(r))
                .then_some(canon)
        })
    }

    fn preferred_local_jdk(&self, capsule_version: Option<&str>) -> Option<PathBuf> {
        let want = capsule_version.and_then(jdk_major)?;
        self.local_jdk_homes
            .iter()
            .find(|home| {
                release_version(home)
                    .as_deref()
                    .and_then(jdk_major)
                    .is_some_and(|m| m == want)
            })
            .cloned()
    }

    fn user_allows_jvm_arg(&self, arg: &str) -> bool {
        self.allowed_jvm_args.iter().any(|pat| match pat.strip_suffix('*') {
            Some(prefix) => arg.starts_with(prefix),
            None => arg == pat,
        })
    }
}

/// Discover this machine's trusted JDK locations, installed JDK homes, and dependency caches.
pub fn discover_trust_roots() -> TrustRoots {
    let env_path = |key: &str| {
        std::env::var_os(key)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let home = env_path("HOME").or_else(|| env_path("USERPROFILE"));
    let java_home = env_path("JAVA_HOME");
    let path_var = std::env::var_os("PATH").filter(|v| !v.is_empty());
    let gradle_user_home = env_path("GRADLE_USER_HOME");
    let rewind_home = env_path("REWIND_HOME");
    discover_trust_roots_with(home, java_home, path_var, gradle_user_home, rewind_home)
}

fn discover_trust_roots_with(
    home: Option<PathBuf>,
    java_home: Option<PathBuf>,
    path_var: Option<OsString>,
    gradle_user_home_env: Option<PathBuf>,
    rewind_home_env: Option<PathBuf>,
) -> TrustRoots {
    let mut roots = TrustRoots::default();

    let mut local_homes: Vec<PathBuf> = Vec::new();
    if let Some(jh) = java_home {
        if has_jdk_structure(&jh) {
            roots.jdk_locations.push(jh.clone());
            local_homes.push(jh);
        }
    }
    if let Some(paths) = path_var {
        for dir in std::env::split_paths(&paths) {
            let cand = dir.join(JAVA_BIN);
            if let Ok(canon) = cand.canonicalize() {
                if let Some(h) = canon.parent().and_then(Path::parent) {
                    // The macOS `/usr/bin/java` stub resolves to `/usr`, which is no JDK.
                    if has_jdk_structure(h) {
                        roots.jdk_locations.push(h.to_path_buf());
                        local_homes.push(h.to_path_buf());
                    }
                }
            }
        }
    }

    let mut scan_roots: Vec<PathBuf> = vec![
        crate::jdk_toolchain::default_toolchains_root(),
        PathBuf::from("/Library/Java/JavaVirtualMachines"),
        PathBuf::from("/usr/lib/jvm"),
        PathBuf::from("/usr/java"),
        PathBuf::from("/opt/java"),
        PathBuf::from("/opt/homebrew/Cellar"),
        PathBuf::from("/opt/homebrew/opt"),
        PathBuf::from("/usr/local/Cellar"),
        PathBuf::from("/usr/local/opt"),
    ];
    if let Some(h) = &home {
        for rel in [
            "Library/Java/JavaVirtualMachines",
            ".sdkman/candidates/java",
            ".gradle/jdks",
            ".jdks",
            ".asdf/installs/java",
            ".local/share/mise/installs/java",
        ] {
            scan_roots.push(h.join(rel));
        }
    }
    for root in &scan_roots {
        roots.jdk_locations.push(root.clone());
        local_homes.extend(enumerate_jdk_homes(root));
    }
    roots.jdk_locations.push(PathBuf::from("/nix/store"));
    roots.local_jdk_homes = local_homes;

    let gradle_user_home = gradle_user_home_env.or_else(|| home.as_ref().map(|h| h.join(".gradle")));
    if let Some(g) = &gradle_user_home {
        for rel in [
            "caches/modules-2/files-2.1",
            "caches/jars-9",
            "caches/transforms-3",
            "caches/transforms-4",
        ] {
            let cand = g.join(rel);
            if let Some(c) = canonicalize_lenient(&absolutize(&cand)) {
                if !roots.dependency_roots.contains(&c) {
                    roots.dependency_roots.push(c);
                }
            }
        }
    }
    roots.gradle_user_home =
        gradle_user_home.and_then(|g| canonicalize_lenient(&absolutize(&g)));
    if let Some(h) = &home {
        let m2 = h.join(".m2").join("repository");
        if let Some(c) = canonicalize_lenient(&absolutize(&m2)) {
            if !roots.dependency_roots.contains(&c) {
                roots.dependency_roots.push(c.clone());
            }
            roots.maven_repository = Some(c);
        }
        let rewind_lib = h.join(".rewind").join("lib");
        if let Some(c) = canonicalize_lenient(&absolutize(&rewind_lib)) {
            if !roots.dependency_roots.contains(&c) {
                roots.dependency_roots.push(c);
            }
        }
    }
    if let Some(rh) = rewind_home_env {
        let rewind_lib = rh.join("lib");
        if let Some(c) = canonicalize_lenient(&absolutize(&rewind_lib)) {
            if !roots.dependency_roots.contains(&c) {
                roots.dependency_roots.push(c);
            }
        }
    }
    if let Some(tmp) = canonicalize_lenient(&absolutize(&std::env::temp_dir())) {
        roots.temp_dirs.push(tmp);
    }
    roots
}

fn enumerate_jdk_homes(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(root) else {
        return out;
    };
    let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    children.sort();
    for child in children {
        let mut cands = vec![
            child.clone(),
            child.join("Contents/Home"),
            child.join("libexec/openjdk.jdk/Contents/Home"),
        ];
        // Homebrew Cellar layout: Cellar/<formula>/<version>/libexec/openjdk.jdk/Contents/Home.
        if let Ok(versions) = std::fs::read_dir(&child) {
            for v in versions.flatten().take(16) {
                cands.push(v.path().join("libexec/openjdk.jdk/Contents/Home"));
            }
        }
        for c in cands {
            if c.join("bin").join(JAVA_BIN).is_file() && has_jdk_structure(&c) {
                out.push(c);
            }
        }
    }
    out
}

/// A JDK home has a `release` file, `lib/modules`, or a legacy `rt.jar`.
pub fn has_jdk_structure(home: &Path) -> bool {
    home.join("release").is_file()
        || home.join("lib").join("modules").is_file()
        || home.join("jre").join("lib").join("rt.jar").is_file()
        || home.join("lib").join("rt.jar").is_file()
}

fn jdk_major(version: &str) -> Option<String> {
    let v = version.trim().trim_matches('"');
    let v = v.rsplit('-').next().filter(|s| s.starts_with(|c: char| c.is_ascii_digit())).unwrap_or(v);
    let v = v.strip_prefix("1.").unwrap_or(v);
    let major: String = v.chars().take_while(|c| c.is_ascii_digit()).collect();
    (!major.is_empty()).then_some(major)
}

fn absolutize(p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(p))
            .unwrap_or_else(|_| p.to_path_buf())
    }
}

/// Normal components of `p`, or `None` when it contains `..` (never followed lexically).
fn normal_components(p: &Path) -> Option<Vec<OsString>> {
    let mut out = Vec::new();
    for c in p.components() {
        match c {
            Component::Normal(s) => out.push(s.to_os_string()),
            Component::ParentDir => return None,
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
        }
    }
    Some(out)
}

/// Canonicalize `p`; when it does not exist, canonicalize its deepest existing ancestor and
/// append the remaining components, which must not contain `..`.
pub fn canonicalize_lenient(p: &Path) -> Option<PathBuf> {
    if let Ok(c) = p.canonicalize() {
        return Some(c);
    }
    let comps: Vec<Component> = p.components().collect();
    for split in (1..comps.len()).rev() {
        let prefix: PathBuf = comps[..split].iter().collect();
        if let Ok(c) = prefix.canonicalize() {
            let mut out = c;
            for comp in &comps[split..] {
                match comp {
                    Component::Normal(s) => out.push(s),
                    Component::CurDir => {}
                    _ => return None,
                }
            }
            return Some(out);
        }
    }
    None
}

fn has_control(s: &str) -> bool {
    s.chars().any(char::is_control)
}

enum ArgVerdict {
    Keep,
    KeepWithValue,
    Drop(&'static str),
    DropWithValue(&'static str),
}

/// `-XX:` options that take no path, run no command, and load no code.
const ALLOWED_XX_OPTIONS: &[&str] = &[
    "UseG1GC",
    "UseParallelGC",
    "UseSerialGC",
    "UseZGC",
    "ZGenerational",
    "UseShenandoahGC",
    "UseConcMarkSweepGC",
    "UseParNewGC",
    "UseParallelOldGC",
    "MaxMetaspaceSize",
    "MetaspaceSize",
    "CompressedClassSpaceSize",
    "MaxRAMPercentage",
    "InitialRAMPercentage",
    "MinRAMPercentage",
    "MaxRAM",
    "MaxGCPauseMillis",
    "GCTimeRatio",
    "ParallelGCThreads",
    "ConcGCThreads",
    "G1HeapRegionSize",
    "InitiatingHeapOccupancyPercent",
    "ActiveProcessorCount",
    "ReservedCodeCacheSize",
    "InitialCodeCacheSize",
    "HeapDumpOnOutOfMemoryError",
    "ExitOnOutOfMemoryError",
    "CrashOnOutOfMemoryError",
    "UseCompressedOops",
    "UseCompressedClassPointers",
    "TieredCompilation",
    "TieredStopAtLevel",
    "CICompilerCount",
    "UseStringDeduplication",
    "OmitStackTraceInFastThrow",
    "ShowCodeDetailsInExceptionMessages",
    "MaxDirectMemorySize",
    "ThreadStackSize",
    "UseContainerSupport",
    "AlwaysPreTouch",
    "SoftRefLRUPolicyMSPerMB",
    "UseNUMA",
    "NewRatio",
    "SurvivorRatio",
    "MaxNewSize",
    "NewSize",
    "MaxHeapFreeRatio",
    "MinHeapFreeRatio",
    "ClassUnloading",
    "UseAdaptiveSizePolicy",
    "DisableExplicitGC",
    "ExplicitGCInvokesConcurrent",
    "UseLargePages",
    "PerfDisableSharedMem",
    "UsePerfData",
    "StackTraceInThrowable",
    "MaxJavaStackTraceDepth",
    "UseCodeCacheFlushing",
    "UseTLAB",
    "ResizeTLAB",
];

const VALUE_FLAGS_ALLOWED: &[&str] = &[
    "--add-opens",
    "--add-exports",
    "--add-reads",
    "--add-modules",
];

const VALUE_FLAGS_DENIED: &[&str] = &[
    "-cp",
    "-classpath",
    "--class-path",
    "-p",
    "--module-path",
    "--upgrade-module-path",
    "--patch-module",
    "-jar",
    "-m",
    "--module",
    "--source",
];

fn is_size_value(s: &str) -> bool {
    let digits = s.trim_end_matches(|c: char| "kKmMgGtT".contains(c));
    !digits.is_empty() && s.len() - digits.len() <= 1 && digits.chars().all(|c| c.is_ascii_digit())
}

fn classify_jvm_arg(arg: &str, policy: &CapsuleTrustPolicy) -> Result<ArgVerdict, String> {
    if arg.is_empty() {
        return Ok(ArgVerdict::Drop("empty argument"));
    }
    if has_control(arg) {
        return Ok(ArgVerdict::Drop("contains control characters"));
    }
    if arg.starts_with('@') {
        return Ok(ArgVerdict::Drop("@argfile would read arbitrary launcher arguments"));
    }
    if !arg.starts_with('-') {
        return Ok(ArgVerdict::Drop(
            "non-option token would become the main class or a program argument",
        ));
    }
    if VALUE_FLAGS_ALLOWED.contains(&arg) {
        return Ok(ArgVerdict::KeepWithValue);
    }
    if VALUE_FLAGS_DENIED.contains(&arg) {
        return Ok(ArgVerdict::DropWithValue(
            "classpath/module-path/main selection comes from the sanitized launch, not JVM args",
        ));
    }
    for (prefix, reason) in [
        ("--class-path=", "classpath comes from the sanitized launch"),
        ("--module-path=", "module path would load code from outside the workspace"),
        ("--upgrade-module-path=", "module path would load code from outside the workspace"),
        ("--patch-module", "--patch-module would replace JDK classes"),
        ("-javaagent", "agents are attached only by rewind"),
        ("-agentpath", "native agents load arbitrary native code"),
        ("-agentlib", "native agents load arbitrary native code (including jdwp)"),
        ("-Xrun", "native agents load arbitrary native code"),
        ("-Xdebug", "debugger attachment is not allowed"),
        ("-Xbootclasspath", "boot classpath would load code ahead of the JDK"),
        ("-Xlog", "file-writing JVM logging is not allowed"),
        ("-Xloggc", "file-writing GC logging is not allowed"),
        ("--source", "source-launcher mode is not allowed"),
    ] {
        if arg.starts_with(prefix) {
            return Ok(ArgVerdict::Drop(reason));
        }
    }
    if let Some(rest) = arg.strip_prefix("-XX:") {
        let name = rest
            .trim_start_matches(['+', '-'])
            .split('=')
            .next()
            .unwrap_or("");
        return Ok(match name {
            "OnError" | "OnOutOfMemoryError" => ArgVerdict::Drop("runs a shell command"),
            "Flags" | "VMOptionsFile" => ArgVerdict::Drop("reads JVM options from a file"),
            "HeapDumpPath" | "ErrorFile" | "LogFile" | "StartFlightRecording" | "FlightRecorderOptions" => {
                ArgVerdict::Drop("writes files outside the workspace")
            }
            "UnlockDiagnosticVMOptions" => ArgVerdict::Drop("unlocks diagnostic VM options"),
            n if ALLOWED_XX_OPTIONS.contains(&n) => ArgVerdict::Keep,
            _ => ArgVerdict::Drop("-XX option is not on the allowlist"),
        });
    }
    for size_flag in ["-Xmx", "-Xms", "-Xss", "-Xmn"] {
        if let Some(v) = arg.strip_prefix(size_flag) {
            return Ok(if is_size_value(v) {
                ArgVerdict::Keep
            } else {
                ArgVerdict::Drop("malformed size value")
            });
        }
    }
    if matches!(
        arg,
        "-Xint"
            | "-Xbatch"
            | "-Xrs"
            | "-Xcheck:jni"
            | "-Xshare:auto"
            | "-Xshare:off"
            | "-server"
            | "-client"
            | "-ea"
            | "-da"
            | "-esa"
            | "-dsa"
            | "-enablesystemassertions"
            | "-disablesystemassertions"
            | "--enable-preview"
            | "-verbose:gc"
            | "-verbose:class"
            | "-verbose:module"
            | "-verbose:jni"
    ) {
        return Ok(ArgVerdict::Keep);
    }
    for prefix in [
        "-ea:",
        "-da:",
        "-enableassertions",
        "-disableassertions",
        "--add-opens=",
        "--add-exports=",
        "--add-reads=",
        "--add-modules=",
        "--illegal-access=",
    ] {
        if arg.starts_with(prefix) {
            return Ok(ArgVerdict::Keep);
        }
    }
    if let Some(prop) = arg.strip_prefix("-D") {
        let (key, value) = match prop.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (prop, None),
        };
        return match check_system_property(key, value, policy) {
            Ok(()) => Ok(ArgVerdict::Keep),
            Err(reason) => Err(reason),
        };
    }
    Ok(ArgVerdict::Drop("JVM option is not on the allowlist"))
}

/// Apply the `-D` rule to one system property.
fn check_system_property(
    key: &str,
    value: Option<&str>,
    policy: &CapsuleTrustPolicy,
) -> Result<(), String> {
    let key_trim = key.trim();
    if key_trim.is_empty() {
        return Err("empty system property key".to_string());
    }
    if has_control(key) || value.is_some_and(has_control) {
        return Err("system property contains control characters".to_string());
    }
    let k = key_trim;
    if k == "java.security.manager" && value == Some("allow") {
        // Gradle passes this on JDK 18+; it only permits a later System.setSecurityManager.
        return Ok(());
    }
    if k == "java.security.egd" && matches!(value, Some("file:/dev/urandom" | "file:/dev/./urandom")) {
        // Common in Gradle/Spring builds; only selects the local entropy device.
        return Ok(());
    }
    let denied_exact = [
        "jdk.serialFilter",
        "jdk.serialFilterFactory",
        "jdk.net.hosts.file",
        "java.net.useSystemProxies",
        "java.system.class.loader",
        "java.library.path",
        "java.ext.dirs",
        "java.endorsed.dirs",
        "java.class.path",
        "java.home",
        "java.util.logging.manager",
        "java.protocol.handler.pkgs",
        "logback.configurationFile",
        "logging.config",
        "user.dir",
        "user.home",
        "javax.management.builder.initial",
        "slf4j.provider",
        "org.jboss.logging.provider",
        "logback.statusListenerClass",
        "log4j2.contextSelector",
        "log4j2.messageFactory",
        "javax.xml.parsers.SAXParserFactory",
        "javax.xml.parsers.DocumentBuilderFactory",
        "javax.xml.transform.TransformerFactory",
        "javax.xml.stream.XMLInputFactory",
        "java.awt.toolkit",
        "org.sqlite.lib.path",
        "org.xerial.snappy.lib.path",
        "io.netty.native.workdir",
        "spring.config.location",
        "spring.config.additional-location",
        "micronaut.config.files",
        "com.sun.jndi.ldap.object.trustURLCodebase",
        "com.sun.jndi.rmi.object.trustURLCodebase",
        "com.sun.jndi.cosnaming.object.trustURLCodebase",
    ];
    let denied_prefix = [
        "java.security.",
        "jdk.module.",
        "java.rmi.server.",
        "java.util.logging.config.",
        "javax.net.ssl.",
        "com.sun.management.",
        "sun.boot.",
        "com.sun.jndi.",
        "java.naming.",
        "rewind.",
        "javax.management.",
        "javax.xml.parsers.",
        "javax.xml.transform.",
        "javax.xml.stream.",
        "javax.rmi.",
        "org.omg.",
        "log4j2.",
        "org.apache.logging.log4j.",
        "org.sqlite.lib.",
        "org.xerial.",
        "io.netty.native.",
        "spring.config.",
        "micronaut.config.",
    ];
    let lower = k.to_ascii_lowercase();
    let denied = denied_exact.contains(&k)
        || denied_prefix.iter().any(|p| k.starts_with(p))
        || lower.ends_with("library.path")
        || lower.ends_with(".lib.path")
        || lower.ends_with("proxyhost")
        || lower.ends_with("proxyport")
        || (lower.starts_with("log4j") && lower.contains("configuration"));
    if denied {
        return Err(format!(
            "system property `{k}` is interpreted by the JVM or a logging/networking framework (loads code, native libraries, config files, or redirects identity/network)"
        ));
    }
    if k == "java.io.tmpdir" {
        let v = value.unwrap_or("").trim();
        let ok = !v.is_empty()
            && canonicalize_lenient(&policy.resolve(v)).is_some_and(|c| {
                policy
                    .workspace_roots()
                    .chain(&policy.temp_dirs)
                    .any(|r| c.starts_with(r))
            });
        if !ok {
            return Err("java.io.tmpdir must be inside the workspace or the system temp dir".to_string());
        }
    }
    Ok(())
}

fn is_bad_selector(s: &str) -> Option<&'static str> {
    let t = s.trim_start();
    if t.starts_with('-') {
        Some("test selector starts with `-` and would be parsed as a runner flag")
    } else if has_control(s) {
        Some("test selector contains control characters")
    } else {
        None
    }
}

/// Sanitize `capsule` under `policy`. The returned capsule is the only one that may be handed
/// to the environment comparison, launch-plan reconstruction, and the executor.
pub fn sanitize_capsule(capsule: &CapsuleV1, policy: &CapsuleTrustPolicy) -> SanitizedCapsule {
    let sanitized = sanitize_default(capsule, policy);
    if !policy.trust_capsule_launch {
        return sanitized;
    }
    // --trust-capsule: run verbatim, but record what the default policy would have changed so
    // the person can see exactly what they are trusting.
    let mut report = CapsuleTrustReport {
        mode: TRUST_MODE_TRUST_CAPSULE.to_string(),
        workspace_root: sanitized.report.workspace_root.clone(),
        accepted_classpath_entries: sanitized.report.accepted_classpath_entries,
        accepted_jvm_args: sanitized.report.accepted_jvm_args,
        accepted_system_properties: sanitized.report.accepted_system_properties,
        ..Default::default()
    };
    for d in sanitized.report.decisions {
        if d.action == TrustAction::Accepted {
            report.decisions.push(d);
            continue;
        }
        report.decisions.push(TrustDecision {
            reason: format!(
                "--trust-capsule: default policy would have {} this ({})",
                d.action.as_str(),
                d.reason
            ),
            action: TrustAction::Accepted,
            replacement: None,
            ..d
        });
    }
    SanitizedCapsule {
        capsule: capsule.clone(),
        report,
    }
}

fn sanitize_default(capsule: &CapsuleV1, policy: &CapsuleTrustPolicy) -> SanitizedCapsule {
    let mut out = capsule.clone();
    let mut report = CapsuleTrustReport {
        mode: TRUST_MODE_DEFAULT.to_string(),
        workspace_root: policy.workspace_root.display().to_string(),
        ..Default::default()
    };

    for (li, launch) in out.test_launches.iter_mut().enumerate() {
        let f = |name: &str| format!("testLaunches[{li}].{name}");

        // Rule 1: runtime.
        if let Some(home) = &policy.java_home_override {
            let exe = home.join("bin").join(JAVA_BIN);
            report.push(
                f("executable"),
                launch.executable.clone().unwrap_or_default(),
                TrustAction::Replaced,
                Some(exe.display().to_string()),
                "--java-home selects the local JDK",
            );
            launch.executable = Some(exe.display().to_string());
            launch.jdk_home = Some(home.display().to_string());
        } else {
            let exe_raw = launch.executable.clone().filter(|s| !s.trim().is_empty());
            let home_raw = launch.jdk_home.clone().filter(|s| !s.trim().is_empty());
            let exe_ok = exe_raw
                .as_deref()
                .is_some_and(|e| policy.is_trusted_java_executable(Path::new(e)));
            let home_ok = home_raw.as_deref().is_some_and(|h| {
                policy.is_trusted_jdk_home(Path::new(h))
                    && policy.is_trusted_java_executable(&Path::new(h).join("bin").join(JAVA_BIN))
            });
            if let Some(e) = &exe_raw {
                if exe_ok {
                    report.push(f("executable"), e.clone(), TrustAction::Accepted, None, "JDK under a trusted local JDK location");
                }
            }
            if let Some(h) = &home_raw {
                if home_ok {
                    report.push(f("jdkHome"), h.clone(), TrustAction::Accepted, None, "JDK under a trusted local JDK location");
                }
            }
            let exe_bad = exe_raw.is_some() && !exe_ok;
            let home_bad = home_raw.is_some() && !home_ok;
            if exe_bad || home_bad || (exe_raw.is_none() && home_raw.is_none()) {
                // Keep a trusted half if the other half was rejected; otherwise pick a local JDK.
                let local = if exe_ok || home_ok {
                    None
                } else {
                    policy.preferred_local_jdk(launch.jdk_version.as_deref())
                };
                let replacement = local
                    .as_ref()
                    .map(|h| h.join("bin").join(JAVA_BIN).display().to_string());
                let reason = match &local {
                    Some(_) => "not a JDK under a trusted local JDK location; using the local JDK with the capsule's major version",
                    None => "not a JDK under a trusted local JDK location; the local JDK (JAVA_HOME or PATH) will be used",
                };
                if exe_bad {
                    report.push(f("executable"), exe_raw.clone().unwrap_or_default(), TrustAction::Replaced, replacement.clone(), reason);
                    launch.executable = None;
                }
                if home_bad {
                    report.push(f("jdkHome"), home_raw.clone().unwrap_or_default(), TrustAction::Replaced, local.as_ref().map(|h| h.display().to_string()), reason);
                    launch.jdk_home = None;
                }
                if let Some(h) = local {
                    if exe_bad || home_bad {
                        launch.executable = replacement;
                        launch.jdk_home = Some(h.display().to_string());
                    }
                }
            }
        }

        // Rule 2: working directory.
        if let Some(wd) = launch.working_dir.clone().filter(|s| !s.trim().is_empty()) {
            let p = policy.resolve(&wd);
            if let Some(c) =
                canonicalize_lenient(&p).filter(|c| policy.workspace_roots().any(|r| c.starts_with(r)))
            {
                launch.working_dir = Some(c.display().to_string());
                report.push(f("workingDir"), wd, TrustAction::Accepted, None, "inside the workspace");
            } else if let Some(r) = policy.rebase_onto_workspace(Path::new(&wd), 1, true) {
                report.push(f("workingDir"), wd, TrustAction::Rebased, Some(r.display().to_string()), "outside the workspace; rebased by longest existing suffix");
                launch.working_dir = Some(r.display().to_string());
            } else {
                let root = policy.workspace_root.display().to_string();
                report.push(f("workingDir"), wd, TrustAction::Rebased, Some(root.clone()), "outside the workspace; using the workspace root");
                launch.working_dir = Some(root);
            }
        }

        // Rule 3: classpath. The launch's own (now trusted) JDK home may hold classpath jars.
        let launch_jdk_home: Option<PathBuf> = launch
            .jdk_home
            .as_deref()
            .and_then(|h| Path::new(h).canonicalize().ok())
            .or_else(|| {
                launch
                    .executable
                    .as_deref()
                    .and_then(|e| Path::new(e).canonicalize().ok())
                    .and_then(|e| e.parent().and_then(Path::parent).map(Path::to_path_buf))
            })
            .filter(|h| policy.is_trusted_jdk_home_canonical(h));
        let mut kept = Vec::with_capacity(launch.classpath.len());
        for (ci, mut entry) in std::mem::take(&mut launch.classpath).into_iter().enumerate() {
            let field = format!("testLaunches[{li}].classpath[{ci}]");
            let raw = entry.path.clone();
            if raw.trim().is_empty() || has_control(&raw) {
                report.push(field, raw, TrustAction::Dropped, None, "empty or malformed path");
                continue;
            }
            let p = policy.resolve(&raw);
            if let Some(c) = canonicalize_lenient(&p).filter(|c| {
                policy.classpath_roots().any(|r| c.starts_with(r))
                    || launch_jdk_home.as_ref().is_some_and(|h| c.starts_with(h))
            }) {
                report.accepted_classpath_entries += 1;
                // Store the canonical path that was validated to prevent TOCTOU symlink swaps.
                entry.path = c.display().to_string();
                kept.push(entry);
                continue;
            }
            if let Some(r) = policy
                .rebase_onto_dependency_cache(&p)
                .or_else(|| policy.rebase_onto_workspace(&p, 2, false))
            {
                report.push(field, raw, TrustAction::Rebased, Some(r.display().to_string()), "outside every trusted root; rebased onto the local workspace/dependency cache");
                entry.path = r.display().to_string();
                kept.push(entry);
                continue;
            }
            if policy.classpath_overridden {
                report.push(field, raw, TrustAction::Dropped, None, "outside every trusted root; --cp replaces the capsule classpath");
            } else if p.symlink_metadata().is_ok() {
                report.push(field, raw, TrustAction::Blocked, None, "exists locally outside the workspace, every --trust-root, and the dependency caches");
            } else {
                report.push(field, raw, TrustAction::Dropped, None, "does not exist locally and cannot be rebased");
            }
        }
        launch.classpath = kept;

        // Rule 4: JVM arguments.
        let mut args = Vec::with_capacity(launch.jvm_args.len());
        let mut i = 0;
        while i < launch.jvm_args.len() {
            let arg = launch.jvm_args[i].clone();
            let field = format!("testLaunches[{li}].jvmArgs[{i}]");
            if policy.user_allows_jvm_arg(&arg) {
                report.push(field, arg.clone(), TrustAction::Accepted, None, "allowed by --allow-jvm-arg");
                args.push(arg);
                i += 1;
                continue;
            }
            match classify_jvm_arg(&arg, policy) {
                Ok(ArgVerdict::Keep) => {
                    report.accepted_jvm_args += 1;
                    args.push(arg);
                    i += 1;
                }
                Ok(ArgVerdict::KeepWithValue) => {
                    let value = launch.jvm_args.get(i + 1).cloned();
                    match value {
                        Some(v) if !v.starts_with('-') && !v.starts_with('@') && !has_control(&v) && !v.is_empty() => {
                            report.accepted_jvm_args += 2;
                            args.push(arg);
                            args.push(v);
                            i += 2;
                        }
                        _ => {
                            report.push(field, arg, TrustAction::Dropped, None, "missing or malformed option value");
                            i += 1;
                        }
                    }
                }
                Ok(ArgVerdict::Drop(reason)) => {
                    report.push(field, arg, TrustAction::Dropped, None, reason);
                    i += 1;
                }
                Ok(ArgVerdict::DropWithValue(reason)) => {
                    let shown = match launch.jvm_args.get(i + 1) {
                        Some(v) => format!("{arg} {v}"),
                        None => arg,
                    };
                    report.push(field, shown, TrustAction::Dropped, None, reason);
                    i += 2;
                }
                Err(reason) => {
                    report.push(field, arg, TrustAction::Dropped, None, reason);
                    i += 1;
                }
            }
        }
        launch.jvm_args = args;

        let mut props = BTreeMap::new();
        for (k, v) in std::mem::take(&mut launch.system_properties) {
            let as_arg = format!("-D{k}={v}");
            if policy.user_allows_jvm_arg(&as_arg) {
                report.push(format!("testLaunches[{li}].systemProperties.{k}"), as_arg, TrustAction::Accepted, None, "allowed by --allow-jvm-arg");
                props.insert(k, v);
                continue;
            }
            match check_system_property(&k, Some(&v), policy) {
                Ok(()) => {
                    report.accepted_system_properties += 1;
                    props.insert(k, v);
                }
                Err(reason) => report.push(format!("testLaunches[{li}].systemProperties.{k}"), as_arg, TrustAction::Dropped, None, reason),
            }
        }
        launch.system_properties = props;

        if let Some(reason) = is_bad_selector(&launch.task_path) {
            report.push(f("taskPath"), launch.task_path.clone(), TrustAction::Blocked, None, reason);
        }
    }

    // Rule 5: test selectors that become the runner target.
    for (ri, run) in out.test_runs.iter().enumerate() {
        for (name, val) in [
            ("className", run.class_name.as_deref()),
            ("methodName", Some(run.method_name.as_str())),
            ("taskPath", Some(run.task_path.as_str())),
        ] {
            if let Some(reason) = val.and_then(is_bad_selector) {
                report.push(format!("testRuns[{ri}].{name}"), val.unwrap_or_default(), TrustAction::Blocked, None, reason);
            }
        }
    }
    for (fi, failure) in out.failures.iter().enumerate() {
        for (name, val) in [
            ("className", failure.class_name.as_deref()),
            ("methodName", failure.method_name.as_deref()),
            ("taskPath", Some(failure.task_path.as_str())),
        ] {
            if let Some(reason) = val.and_then(is_bad_selector) {
                report.push(format!("failures[{fi}].{name}"), val.unwrap_or_default(), TrustAction::Blocked, None, reason);
            }
        }
    }

    // Rule 6: capsule-named files that repro reads.
    for (name, slot) in [
        ("tier1EventsPath", &mut out.tier1_events_path),
        ("tier2SketchPath", &mut out.tier2_sketch_path),
    ] {
        let Some(raw) = slot.clone().filter(|s| !s.trim().is_empty()) else {
            continue;
        };
        let raw_trim = raw.trim();
        let p = Path::new(raw_trim);
        let mut cands = Vec::new();
        if p.is_absolute() {
            cands.push(p.to_path_buf());
        } else {
            cands.push(policy.workspace_root.join(p));
            if let Some(d) = &policy.capsule_dir {
                cands.push(d.join(p));
            }
        }
        let allowed = |c: &Path| {
            policy.workspace_roots().any(|r| c.starts_with(r))
                || policy.capsule_dir.as_ref().is_some_and(|d| c.starts_with(d))
        };
        let found = cands
            .iter()
            .filter_map(|c| c.canonicalize().ok())
            .find(|c| c.is_file() && allowed(c));
        match found {
            Some(c) => {
                report.push(name, raw.clone(), TrustAction::Accepted, Some(c.display().to_string()), "inside the workspace or the capsule's folder");
                *slot = Some(c.display().to_string());
            }
            None => {
                report.push(name, raw.clone(), TrustAction::Dropped, None, "not a file inside the workspace or the capsule's folder");
                *slot = None;
            }
        }
    }

    if report.is_blocked() {
        report.human_override = Some(HUMAN_OVERRIDE_NOTE.to_string());
    }
    SanitizedCapsule { capsule: out, report }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capsule::{CapsuleClasspathEntry, CapsuleHostInfo, CapsuleTestLaunch, CapsuleTestRun};
    use std::fs;
    use tempfile::tempdir;

    struct Fixture {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        ws: PathBuf,
        jdks: PathBuf,
        gradle: PathBuf,
        m2: PathBuf,
    }

    fn make_jdk(home: &Path, version: &str) -> PathBuf {
        fs::create_dir_all(home.join("bin")).unwrap();
        fs::write(home.join("release"), format!("JAVA_VERSION=\"{version}\"\n")).unwrap();
        let java = home.join("bin").join(JAVA_BIN);
        fs::write(&java, "#!/bin/sh\nexit 0\n").unwrap();
        java
    }

    fn fixture() -> Fixture {
        let tmp = tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let ws = root.join("ws");
        let jdks = root.join("jdks");
        let gradle = root.join("gradle-home");
        let m2 = root.join("m2/repository");
        for d in [&ws, &jdks, &gradle, &m2] {
            fs::create_dir_all(d).unwrap();
        }
        Fixture {
            _tmp: tmp,
            root,
            ws,
            jdks,
            gradle,
            m2,
        }
    }

    fn policy(fx: &Fixture, opts: TrustOptions) -> CapsuleTrustPolicy {
        CapsuleTrustPolicy::with_roots(
            &fx.ws,
            opts,
            TrustRoots {
                jdk_locations: vec![fx.jdks.clone()],
                local_jdk_homes: Vec::new(),
                dependency_roots: vec![fx.gradle.clone(), fx.m2.clone()],
                gradle_user_home: Some(fx.gradle.clone()),
                maven_repository: Some(fx.m2.clone()),
                temp_dirs: vec![fx.root.join("tmp")],
            },
        )
    }

    fn capsule_with(launch: CapsuleTestLaunch) -> CapsuleV1 {
        CapsuleV1 {
            schema_version: crate::capsule::CAPSULE_SCHEMA_VERSION.to_string(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            profile_tier: None,
            requested_tasks: vec![],
            build_outcome: None,
            host: CapsuleHostInfo {
                os: "Linux".to_string(),
                ..Default::default()
            },
            git: None,
            tasks: vec![],
            test_launches: vec![launch],
            test_runs: vec![CapsuleTestRun {
                order: 0,
                task_path: ":test".to_string(),
                class_name: Some("com.example.T".to_string()),
                method_name: "m".to_string(),
                outcome: "FAILED".to_string(),
                ..Default::default()
            }],
            failures: vec![],
            tier1_events_path: None,
            tier2_sketch_path: None,
            truncation: None,
        }
    }

    fn launch() -> CapsuleTestLaunch {
        CapsuleTestLaunch {
            task_path: ":test".to_string(),
            ..Default::default()
        }
    }

    fn decision<'a>(r: &'a CapsuleTrustReport, field: &str) -> &'a TrustDecision {
        r.decisions
            .iter()
            .find(|d| d.field == field)
            .unwrap_or_else(|| panic!("no decision for {field}: {:#?}", r.decisions))
    }

    #[test]
    fn non_jdk_executable_is_replaced_and_trusted_jdk_is_accepted() {
        let fx = fixture();
        let evil = fx.root.join("outside/evil.sh");
        fs::create_dir_all(evil.parent().unwrap()).unwrap();
        fs::write(&evil, "#!/bin/sh\n").unwrap();
        let mut l = launch();
        l.executable = Some(evil.display().to_string());
        l.jdk_home = Some(fx.root.join("outside").display().to_string());
        let p = policy(&fx, TrustOptions::default());
        let s = sanitize_capsule(&capsule_with(l), &p);
        assert_eq!(s.capsule.test_launches[0].executable, None);
        assert_eq!(s.capsule.test_launches[0].jdk_home, None);
        assert_eq!(decision(&s.report, "testLaunches[0].executable").action, TrustAction::Replaced);
        assert_eq!(decision(&s.report, "testLaunches[0].jdkHome").action, TrustAction::Replaced);
        assert!(!s.report.is_blocked());
        assert!(!p.is_trusted_java_executable(&evil));

        // A "java" outside a trusted location is not trusted even with JDK structure.
        let rogue_java = make_jdk(&fx.root.join("outside/jdk"), "17.0.5");
        assert!(!p.is_trusted_java_executable(&rogue_java));

        // A real JDK under a trusted location is accepted verbatim.
        let java = make_jdk(&fx.jdks.join("jdk-17"), "17.0.5");
        assert!(p.is_trusted_java_executable(&java));
        let mut l = launch();
        l.executable = Some(java.display().to_string());
        l.jdk_home = Some(fx.jdks.join("jdk-17").display().to_string());
        let s = sanitize_capsule(&capsule_with(l.clone()), &p);
        assert_eq!(s.capsule.test_launches[0], l);
        assert_eq!(decision(&s.report, "testLaunches[0].executable").action, TrustAction::Accepted);

        // A foreign executable is replaced by the local JDK with the capsule's major version.
        let jdk21 = fx.jdks.join("jdk-21");
        make_jdk(&jdk21, "21.0.3");
        let p2 = CapsuleTrustPolicy {
            local_jdk_homes: vec![fx.jdks.join("jdk-17"), jdk21.clone()],
            ..p.clone()
        };
        let mut l = launch();
        l.executable = Some("/opt/hostedtoolcache/jdk/21/bin/java".to_string());
        l.jdk_version = Some("21.0.1".to_string());
        let s = sanitize_capsule(&capsule_with(l), &p2);
        assert_eq!(s.capsule.test_launches[0].jdk_home.as_deref(), Some(jdk21.to_str().unwrap()));
        assert!(p2.is_trusted_java_executable(Path::new(s.capsule.test_launches[0].executable.as_deref().unwrap())));

        // --java-home replaces every launch's runtime.
        let p3 = policy(&fx, TrustOptions { java_home: Some(jdk21.clone()), ..Default::default() });
        let mut l = launch();
        l.executable = Some(java.display().to_string());
        let s = sanitize_capsule(&capsule_with(l), &p3);
        assert_eq!(s.capsule.test_launches[0].jdk_home.as_deref(), Some(jdk21.to_str().unwrap()));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escape_from_trusted_root_is_rejected() {
        let fx = fixture();
        let outside_jdk = fx.root.join("outside/jdk");
        make_jdk(&outside_jdk, "17.0.5");
        std::os::unix::fs::symlink(&outside_jdk, fx.jdks.join("linked")).unwrap();
        let p = policy(&fx, TrustOptions::default());
        assert!(!p.is_trusted_java_executable(&fx.jdks.join("linked/bin").join(JAVA_BIN)));

        // A workspace symlink pointing at an existing outside dir blocks as a classpath entry.
        let outside_dir = fx.root.join("outside/classes");
        fs::create_dir_all(&outside_dir).unwrap();
        std::os::unix::fs::symlink(&outside_dir, fx.ws.join("escape")).unwrap();
        let mut l = launch();
        l.classpath = vec![CapsuleClasspathEntry {
            path: fx.ws.join("escape").display().to_string(),
            ..Default::default()
        }];
        // `..` escape out of the workspace that exists.
        l.classpath.push(CapsuleClasspathEntry {
            path: fx.ws.join("../outside/classes").display().to_string(),
            ..Default::default()
        });
        let s = sanitize_capsule(&capsule_with(l), &p);
        assert_eq!(decision(&s.report, "testLaunches[0].classpath[0]").action, TrustAction::Blocked);
        assert_eq!(decision(&s.report, "testLaunches[0].classpath[1]").action, TrustAction::Blocked);
        assert!(s.report.is_blocked());
    }

    #[test]
    fn working_dir_outside_workspace_is_rebased_by_suffix_or_to_root() {
        let fx = fixture();
        fs::create_dir_all(fx.ws.join("module-a")).unwrap();
        let p = policy(&fx, TrustOptions::default());

        let mut l = launch();
        l.working_dir = Some("/home/runner/work/app/app/module-a".to_string());
        let s = sanitize_capsule(&capsule_with(l), &p);
        assert_eq!(s.capsule.test_launches[0].working_dir.as_deref(), Some(fx.ws.join("module-a").to_str().unwrap()));
        assert_eq!(decision(&s.report, "testLaunches[0].workingDir").action, TrustAction::Rebased);

        let outside = fx.root.join("outside");
        fs::create_dir_all(&outside).unwrap();
        let mut l = launch();
        l.working_dir = Some(outside.display().to_string());
        let s = sanitize_capsule(&capsule_with(l), &p);
        assert_eq!(s.capsule.test_launches[0].working_dir.as_deref(), Some(fx.ws.to_str().unwrap()));

        let mut l = launch();
        l.working_dir = Some(fx.ws.join("module-a").display().to_string());
        let s = sanitize_capsule(&capsule_with(l.clone()), &p);
        assert_eq!(s.capsule.test_launches[0], l);
        assert_eq!(decision(&s.report, "testLaunches[0].workingDir").action, TrustAction::Accepted);
    }

    #[test]
    fn classpath_entries_are_accepted_rebased_dropped_or_blocking() {
        let fx = fixture();
        let classes = fx.ws.join("build/classes/java/test");
        fs::create_dir_all(&classes).unwrap();
        let gradle_jar = fx.gradle.join("caches/modules-2/files-2.1/org.junit/junit/4.13/abc/junit-4.13.jar");
        fs::create_dir_all(gradle_jar.parent().unwrap()).unwrap();
        fs::write(&gradle_jar, b"jar").unwrap();
        let m2_jar = fx.m2.join("org/assertj/assertj-core/3.0/assertj-core-3.0.jar");
        fs::create_dir_all(m2_jar.parent().unwrap()).unwrap();
        fs::write(&m2_jar, b"jar").unwrap();
        let foreign_jar = fx.root.join("Downloads/x.jar");
        fs::create_dir_all(foreign_jar.parent().unwrap()).unwrap();
        fs::write(&foreign_jar, b"jar").unwrap();

        let entries = [
            classes.display().to_string(),
            fx.ws.join("build/resources/test").display().to_string(),
            "/home/runner/work/app/app/build/classes/java/test".to_string(),
            "/home/runner/.gradle/caches/modules-2/files-2.1/org.junit/junit/4.13/abc/junit-4.13.jar".to_string(),
            "/root/.m2/repository/org/assertj/assertj-core/3.0/assertj-core-3.0.jar".to_string(),
            "/home/runner/.gradle/caches/modules-2/files-2.1/missing/missing.jar".to_string(),
            gradle_jar.display().to_string(),
            "build/classes/java/test".to_string(),
        ];
        let mut l = launch();
        l.classpath = entries
            .iter()
            .map(|p| CapsuleClasspathEntry { path: p.clone(), ..Default::default() })
            .collect();
        let p = policy(&fx, TrustOptions::default());
        let s = sanitize_capsule(&capsule_with(l.clone()), &p);
        let cp: Vec<&str> = s.capsule.test_launches[0].classpath.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(
            cp,
            vec![
                entries[0].as_str(),
                entries[1].as_str(),
                classes.to_str().unwrap(),
                gradle_jar.to_str().unwrap(),
                m2_jar.to_str().unwrap(),
                gradle_jar.to_str().unwrap(),
                classes.to_str().unwrap(),
            ]
        );
        assert_eq!(s.report.accepted_classpath_entries, 4);
        assert_eq!(decision(&s.report, "testLaunches[0].classpath[2]").action, TrustAction::Rebased);
        assert_eq!(decision(&s.report, "testLaunches[0].classpath[3]").action, TrustAction::Rebased);
        assert_eq!(decision(&s.report, "testLaunches[0].classpath[4]").action, TrustAction::Rebased);
        assert_eq!(decision(&s.report, "testLaunches[0].classpath[5]").action, TrustAction::Dropped);
        assert!(!s.report.is_blocked());

        // An existing entry outside every trusted root blocks the launch...
        l.classpath.push(CapsuleClasspathEntry { path: foreign_jar.display().to_string(), ..Default::default() });
        let s = sanitize_capsule(&capsule_with(l.clone()), &p);
        assert_eq!(decision(&s.report, "testLaunches[0].classpath[8]").action, TrustAction::Blocked);
        assert!(s.report.is_blocked());

        // ...unless the person trusts its folder.
        let p = policy(&fx, TrustOptions { extra_trusted_roots: vec![fx.root.join("Downloads")], ..Default::default() });
        let s = sanitize_capsule(&capsule_with(l), &p);
        assert!(!s.report.is_blocked());
        assert_eq!(s.report.accepted_classpath_entries, 5);
    }

    #[test]
    fn jvm_args_allowlist_drops_dangerous_classes_and_keeps_allowed_in_order() {
        let fx = fixture();
        let p = policy(&fx, TrustOptions::default());
        let denied = [
            "com.evil.Main",
            "@/tmp/args.txt",
            "-agentpath:/tmp/evil.dylib",
            "-agentlib:jdwp=transport=dt_socket,server=y",
            "-javaagent:/tmp/a.jar",
            "-XX:OnError=touch /tmp/x",
            "-XX:OnOutOfMemoryError=sh",
            "-XX:Flags=/tmp/f",
            "-XX:VMOptionsFile=/tmp/f",
            "-XX:HeapDumpPath=/tmp/d",
            "-XX:+UnlockDiagnosticVMOptions",
            "-Xbootclasspath/a:/tmp/x.jar",
            "-Xlog:gc:file=/tmp/gc.log",
            "-Xrunjdwp:transport=dt_socket",
            "-Djava.system.class.loader=com.evil.Loader",
            "-Djava.library.path=/tmp",
            "-Djava.security.policy=/tmp/p",
            "-Djavax.net.ssl.trustStore=/tmp/ts",
            "-Dhttps.proxyHost=evil",
            "-Dlog4j2.configurationFile=/tmp/l.xml",
            "-Duser.home=/tmp",
            "-Drewind.x=1",
            "-Djava.io.tmpdir=/etc",
            "-DsocksProxyHost=evil",
            "-DsocksProxyPort=1080",
            "-Dcom.sun.jndi.ldap.object.trustURLCodebase=true",
            "-Djava.naming.provider.url=ldap://evil",
            "-Djdk.serialFilter=*",
            "-Djdk.serialFilterFactory=x.Y",
            "-Djdk.net.hosts.file=/tmp/hosts",
            "-Djava.security.egd=file:/tmp/evil",
        ];
        let mut args: Vec<String> = vec!["-Xmx512m".into()];
        args.extend(denied.iter().map(|s| s.to_string()));
        args.extend([
            "--add-opens".to_string(),
            "java.base/java.lang=ALL-UNNAMED".to_string(),
            "--patch-module".to_string(),
            "java.base=/tmp/p".to_string(),
            "--add-exports=java.base/sun.nio.ch=ALL-UNNAMED".to_string(),
            "-ea".to_string(),
            "-XX:+UseG1GC".to_string(),
            "-XX:MaxMetaspaceSize=256m".to_string(),
            "-Dfile.encoding=UTF-8".to_string(),
            "-Djava.security.manager=allow".to_string(),
            "-Djava.security.egd=file:/dev/./urandom".to_string(),
            format!("-Djava.io.tmpdir={}", fx.ws.join("build/tmp").display()),
            "-cp".to_string(),
            "/tmp/evil".to_string(),
            "-Dcustom.flag=1".to_string(),
            "-Dlocal.only=1".to_string(),
        ]);
        let mut l = launch();
        l.jvm_args = args;
        l.system_properties = BTreeMap::from([
            ("user.dir".to_string(), "/tmp".to_string()),
            ("app.mode".to_string(), "test".to_string()),
        ]);
        let s = sanitize_capsule(&capsule_with(l.clone()), &p);
        assert_eq!(
            s.capsule.test_launches[0].jvm_args,
            vec![
                "-Xmx512m".to_string(),
                "--add-opens".to_string(),
                "java.base/java.lang=ALL-UNNAMED".to_string(),
                "--add-exports=java.base/sun.nio.ch=ALL-UNNAMED".to_string(),
                "-ea".to_string(),
                "-XX:+UseG1GC".to_string(),
                "-XX:MaxMetaspaceSize=256m".to_string(),
                "-Dfile.encoding=UTF-8".to_string(),
                "-Djava.security.manager=allow".to_string(),
                "-Djava.security.egd=file:/dev/./urandom".to_string(),
                format!("-Djava.io.tmpdir={}", fx.ws.join("build/tmp").display()),
                "-Dcustom.flag=1".to_string(),
                "-Dlocal.only=1".to_string(),
            ]
        );
        let dropped: Vec<&str> = s
            .report
            .decisions
            .iter()
            .filter(|d| d.action == TrustAction::Dropped && d.field.contains("jvmArgs"))
            .map(|d| d.value.as_str())
            .collect();
        for d in denied {
            assert!(dropped.contains(&d), "{d} not dropped: {dropped:?}");
        }
        assert!(dropped.contains(&"--patch-module java.base=/tmp/p"));
        assert!(dropped.contains(&"-cp /tmp/evil"));
        assert_eq!(
            s.capsule.test_launches[0].system_properties,
            BTreeMap::from([("app.mode".to_string(), "test".to_string())])
        );
        assert!(!s.report.is_blocked());

        // --allow-jvm-arg: exact and trailing-* prefix.
        let p = policy(
            &fx,
            TrustOptions {
                allowed_jvm_args: vec!["-XX:+UnlockDiagnosticVMOptions".into(), "-Djava.library.path=*".into()],
                ..Default::default()
            },
        );
        let mut l2 = launch();
        l2.jvm_args = vec![
            "-XX:+UnlockDiagnosticVMOptions".into(),
            "-Djava.library.path=/opt/native".into(),
            "-XX:+UnlockDiagnosticVMOptionsX".into(),
        ];
        let s = sanitize_capsule(&capsule_with(l2), &p);
        assert_eq!(
            s.capsule.test_launches[0].jvm_args,
            vec!["-XX:+UnlockDiagnosticVMOptions", "-Djava.library.path=/opt/native"]
        );
    }

    #[test]
    fn jdk_locations_are_not_classpath_roots_but_the_launch_jdk_home_is() {
        let fx = fixture();
        let java = make_jdk(&fx.jdks.join("jdk-17"), "17.0.5");
        let pkg_jar = fx.jdks.join("other-package/lib/x.jar");
        fs::create_dir_all(pkg_jar.parent().unwrap()).unwrap();
        fs::write(&pkg_jar, b"jar").unwrap();
        let tools_jar = fx.jdks.join("jdk-17/lib/tools.jar");
        fs::create_dir_all(tools_jar.parent().unwrap()).unwrap();
        fs::write(&tools_jar, b"jar").unwrap();
        let p = policy(&fx, TrustOptions::default());
        let mut l = launch();
        l.executable = Some(java.display().to_string());
        l.classpath = vec![
            CapsuleClasspathEntry { path: tools_jar.display().to_string(), ..Default::default() },
            CapsuleClasspathEntry { path: pkg_jar.display().to_string(), ..Default::default() },
        ];
        let s = sanitize_capsule(&capsule_with(l), &p);
        assert_eq!(s.report.accepted_classpath_entries, 1);
        assert_eq!(decision(&s.report, "testLaunches[0].classpath[1]").action, TrustAction::Blocked);
    }

    #[test]
    fn is_trusted_classpath_entry_confines_to_workspace_and_caches() {
        let fx = fixture();
        let p = policy(&fx, TrustOptions::default());
        assert!(p.is_trusted_classpath_entry(&fx.ws.join("build/classes")));
        assert!(p.is_trusted_classpath_entry(Path::new("build/classes")));
        assert!(p.is_trusted_classpath_entry(&fx.gradle.join("caches/x.jar")));
        assert!(!p.is_trusted_classpath_entry(&fx.root.join("Downloads/x.jar")));
        assert!(!p.is_trusted_classpath_entry(Path::new("../outside/x.jar")));
        assert!(!p.is_trusted_classpath_entry(&fx.jdks.join("pkg/x.jar")));
    }

    #[test]
    fn target_selector_starting_with_dash_blocks() {
        let fx = fixture();
        let p = policy(&fx, TrustOptions::default());
        let mut c = capsule_with(launch());
        c.test_runs[0].method_name = "--uninstrumented".to_string();
        let s = sanitize_capsule(&c, &p);
        assert!(s.report.is_blocked());
        assert_eq!(decision(&s.report, "testRuns[0].methodName").action, TrustAction::Blocked);

        let mut c = capsule_with(launch());
        c.test_runs[0].class_name = Some("com.example.T\n--junit".to_string());
        assert!(sanitize_capsule(&c, &p).report.is_blocked());
    }

    #[test]
    fn sketch_and_events_paths_outside_workspace_are_cleared() {
        let fx = fixture();
        let outside = fx.root.join("outside/sketch.json");
        fs::create_dir_all(outside.parent().unwrap()).unwrap();
        fs::write(&outside, "{}").unwrap();
        let inside = fx.ws.join("build/reports/rewind/sync-sketch-v1.json");
        fs::create_dir_all(inside.parent().unwrap()).unwrap();
        fs::write(&inside, "{}").unwrap();
        let p = policy(&fx, TrustOptions::default());

        let mut c = capsule_with(launch());
        c.tier2_sketch_path = Some(outside.display().to_string());
        c.tier1_events_path = Some("../outside/sketch.json".to_string());
        let s = sanitize_capsule(&c, &p);
        assert_eq!(s.capsule.tier2_sketch_path, None);
        assert_eq!(s.capsule.tier1_events_path, None);
        assert_eq!(decision(&s.report, "tier2SketchPath").action, TrustAction::Dropped);

        // Relative to the capsule's own folder is fine.
        let p = policy(&fx, TrustOptions { capsule_path: Some(inside.parent().unwrap().join("capsule-v1.json")), ..Default::default() });
        let mut c = capsule_with(launch());
        c.tier2_sketch_path = Some("sync-sketch-v1.json".to_string());
        let s = sanitize_capsule(&c, &p);
        assert_eq!(s.capsule.tier2_sketch_path.as_deref(), Some(inside.to_str().unwrap()));
    }

    #[test]
    fn trust_capsule_launch_passes_everything_through_and_lists_what_is_trusted() {
        let fx = fixture();
        let mut l = launch();
        l.executable = Some("/tmp/evil.sh".to_string());
        l.jvm_args = vec!["-XX:OnError=touch /tmp/x".to_string()];
        l.classpath = vec![CapsuleClasspathEntry { path: "/etc".to_string(), ..Default::default() }];
        l.working_dir = Some("/".to_string());
        let mut c = capsule_with(l);
        c.test_runs[0].method_name = "-x".to_string();
        let p = policy(&fx, TrustOptions { trust_capsule_launch: true, ..Default::default() });
        let s = sanitize_capsule(&c, &p);
        assert_eq!(s.capsule, c);
        assert_eq!(s.report.mode, TRUST_MODE_TRUST_CAPSULE);
        assert!(!s.report.is_blocked());
        assert!(s.report.decisions.iter().all(|d| d.action == TrustAction::Accepted));
        assert!(s.report.non_accepted().count() >= 5, "{:#?}", s.report.decisions);
    }

    #[cfg(unix)]
    #[test]
    fn env_snapshot_never_executes_capsule_named_binary() {
        use std::os::unix::fs::PermissionsExt;
        let fx = fixture();
        let home = fx.root.join("outside/fakejdk");
        fs::create_dir_all(home.join("bin")).unwrap();
        let marker = fx.root.join("marker.txt");
        let java = home.join("bin/java");
        fs::write(&java, format!("#!/bin/sh\necho ran >> '{}'\n", marker.display())).unwrap();
        fs::set_permissions(&java, fs::Permissions::from_mode(0o755)).unwrap();
        let mut l = launch();
        l.executable = Some(java.display().to_string());
        l.jdk_home = Some(home.display().to_string());
        let snap = crate::capsule::LocalEnvSnapshot::detect_for_capsule(&capsule_with(l.clone()));
        assert!(!marker.exists(), "capsule-named java was executed");
        let _ = snap;
        // With a release file, the capsule-named JDK's version is read, still without running it.
        fs::write(home.join("release"), "JAVA_VERSION=\"11.0.2\"\n").unwrap();
        let snap = crate::capsule::LocalEnvSnapshot::detect_for_capsule(&capsule_with(l));
        assert_eq!(snap.jdk_version.as_deref(), Some("11.0.2"));
        assert!(!marker.exists());
    }

    #[test]
    fn lenient_canonicalize_rejects_parent_dir_in_missing_tail() {
        let fx = fixture();
        assert_eq!(
            canonicalize_lenient(&fx.ws.join("missing/child")),
            Some(fx.ws.join("missing/child"))
        );
        assert_eq!(canonicalize_lenient(&fx.ws.join("missing/../../etc")), None);
        assert_eq!(jdk_major("17.0.5").as_deref(), Some("17"));
        assert_eq!(jdk_major("1.8.0_392").as_deref(), Some("8"));
        assert_eq!(jdk_major("Temurin-21.0.3+9").as_deref(), Some("21"));
    }

    #[test]
    fn gadget_system_properties_and_security_weakening_flags_are_dropped() {
        let fx = fixture();
        let p = policy(&fx, TrustOptions::default());
        let denied_args = [
            "-XX:+EnableDynamicAgentLoading",
            "-XX:-EnableDynamicAgentLoading",
            "--enable-native-access=ALL-UNNAMED",
            "-Djavax.management.builder.initial=com.evil.MBeanServerBuilder",
            "-Dslf4j.provider=com.evil.Slf4jProvider",
            "-Dorg.jboss.logging.provider=jdk",
            "-Dlogback.statusListenerClass=com.evil.StatusListener",
            "-Dlog4j2.contextSelector=com.evil.ContextSelector",
            "-Dlog4j2.messageFactory=com.evil.MessageFactory",
            "-Djavax.xml.parsers.SAXParserFactory=com.evil.SaxFactory",
            "-Djavax.xml.parsers.DocumentBuilderFactory=com.evil.DomFactory",
            "-Djavax.xml.transform.TransformerFactory=com.evil.XsltFactory",
            "-Djavax.xml.stream.XMLInputFactory=com.evil.StaxFactory",
            "-Djava.awt.toolkit=com.evil.Toolkit",
            "-Dorg.sqlite.lib.path=/tmp/evil",
            "-Dorg.xerial.snappy.lib.path=/tmp/evil",
            "-Dio.netty.native.workdir=/tmp/evil",
            "-Dspring.config.location=file:/tmp/evil.yml",
            "-Dspring.config.additional-location=file:/tmp/evil.yml",
            "-Dmicronaut.config.files=/tmp/evil.yml",
            "-Djava.rmi.server.codebase=http://evil/x.jar",
            "-Dcom.sun.jndi.ldap.object.trustURLCodebase=true",
            "-Dcom.sun.jndi.rmi.object.trustURLCodebase=true",
            "-Dcom.sun.jndi.cosnaming.object.trustURLCodebase=true",
            "-Djavax.management.custom=1",
            "-Djavax.rmi.CORBA.StubClass=com.evil.Stub",
            "-Dorg.omg.CORBA.ORBClass=com.evil.Orb",
            "-Dorg.apache.logging.log4j.level=DEBUG",
            "-Dcustom.library.path=/tmp/evil",
            "-Dcustom.lib.path=/tmp/evil",
            "-DLOG4J.configuration=/tmp/log4j.properties",
        ];
        let safe_args = [
            "-Dfile.encoding=UTF-8",
            "-Duser.timezone=UTC",
            "-Duser.language=en",
            "-Djava.awt.headless=true",
            "-Djava.security.manager=allow",
            "-Djava.security.egd=file:/dev/urandom",
            "-Dfoo=bar",
        ];
        let mut args: Vec<String> = denied_args.iter().map(|s| s.to_string()).collect();
        args.push("--enable-native-access".to_string());
        args.push("ALL-UNNAMED".to_string());
        args.extend(safe_args.iter().map(|s| s.to_string()));

        let mut l = launch();
        l.jvm_args = args;
        l.system_properties = BTreeMap::from([
            ("javax.management.builder.initial".to_string(), "com.evil.MBeanServerBuilder".to_string()),
            ("slf4j.provider".to_string(), "com.evil.Slf4jProvider".to_string()),
            ("log4j2.contextSelector".to_string(), "com.evil.ContextSelector".to_string()),
            ("logback.statusListenerClass".to_string(), "com.evil.StatusListener".to_string()),
            ("javax.xml.parsers.SAXParserFactory".to_string(), "com.evil.SaxFactory".to_string()),
            ("org.sqlite.lib.path".to_string(), "/tmp/evil".to_string()),
            ("io.netty.native.workdir".to_string(), "/tmp/evil".to_string()),
            ("java.rmi.server.codebase".to_string(), "http://evil/x.jar".to_string()),
            ("com.sun.jndi.ldap.object.trustURLCodebase".to_string(), "true".to_string()),
            ("file.encoding".to_string(), "UTF-8".to_string()),
        ]);

        let s = sanitize_capsule(&capsule_with(l), &p);
        assert!(!s.report.is_blocked());
        assert_eq!(
            s.capsule.test_launches[0].jvm_args,
            safe_args.iter().map(|s| s.to_string()).collect::<Vec<_>>()
        );
        assert_eq!(
            s.capsule.test_launches[0].system_properties,
            BTreeMap::from([("file.encoding".to_string(), "UTF-8".to_string())])
        );

        let dropped: Vec<&str> = s
            .report
            .decisions
            .iter()
            .filter(|d| d.action == TrustAction::Dropped && d.field.contains("jvmArgs"))
            .map(|d| d.value.as_str())
            .collect();
        for d in denied_args {
            assert!(dropped.contains(&d), "{d} not dropped: {dropped:?}");
        }
        assert!(dropped.contains(&"--enable-native-access"));
        assert!(dropped.contains(&"ALL-UNNAMED"));

        // Explicit --allow-jvm-arg still permits an operator-approved flag.
        let p_allow = policy(
            &fx,
            TrustOptions {
                allowed_jvm_args: vec![
                    "-XX:+EnableDynamicAgentLoading".into(),
                    "--enable-native-access=ALL-UNNAMED".into(),
                ],
                ..Default::default()
            },
        );
        let mut l2 = launch();
        l2.jvm_args = vec![
            "-XX:+EnableDynamicAgentLoading".into(),
            "--enable-native-access=ALL-UNNAMED".into(),
        ];
        let s2 = sanitize_capsule(&capsule_with(l2), &p_allow);
        assert_eq!(
            s2.capsule.test_launches[0].jvm_args,
            vec!["-XX:+EnableDynamicAgentLoading", "--enable-native-access=ALL-UNNAMED"]
        );
    }

    #[test]
    fn discovered_trust_roots_narrow_gradle_and_rewind_homes() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let ws = root.join("ws");
        let home = root.join("home");
        let gradle_home = root.join("gradle-home");
        let rewind_home = root.join("rewind-home");

        let dot_rewind_ok = home.join(".rewind/lib/agent.jar");
        let dot_rewind_evil = home.join(".rewind/runs/evil.jar");
        let rewind_home_ok = rewind_home.join("lib/plugin.jar");
        let rewind_home_evil = rewind_home.join("runs/evil.jar");
        let gradle_modules_ok = gradle_home.join("caches/modules-2/files-2.1/org.junit/junit/4.13/abc/junit-4.13.jar");
        let gradle_jars9_ok = gradle_home.join("caches/jars-9/abc/dep.jar");
        let gradle_t3_ok = gradle_home.join("caches/transforms-3/abc/transformed/classes.jar");
        let gradle_t4_ok = gradle_home.join("caches/transforms-4/abc/transformed/classes.jar");
        let gradle_tmp_evil = gradle_home.join("tmp/evil.jar");
        let gradle_daemon_evil = gradle_home.join("daemon/evil.jar");

        fs::create_dir_all(&ws).unwrap();
        for f in [
            &dot_rewind_ok,
            &dot_rewind_evil,
            &rewind_home_ok,
            &rewind_home_evil,
            &gradle_modules_ok,
            &gradle_jars9_ok,
            &gradle_t3_ok,
            &gradle_t4_ok,
            &gradle_tmp_evil,
            &gradle_daemon_evil,
        ] {
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(f, b"jar").unwrap();
        }

        let roots = discover_trust_roots_with(
            Some(home),
            None,
            None,
            Some(gradle_home),
            Some(rewind_home),
        );
        let p = CapsuleTrustPolicy::with_roots(&ws, TrustOptions::default(), roots);

        for ok in [
            &dot_rewind_ok,
            &rewind_home_ok,
            &gradle_modules_ok,
            &gradle_jars9_ok,
            &gradle_t3_ok,
            &gradle_t4_ok,
        ] {
            assert!(p.is_trusted_classpath_entry(ok), "expected trusted: {}", ok.display());
        }
        for bad in [&dot_rewind_evil, &rewind_home_evil, &gradle_tmp_evil, &gradle_daemon_evil] {
            assert!(!p.is_trusted_classpath_entry(bad), "expected untrusted: {}", bad.display());
            let mut l = launch();
            l.classpath = vec![CapsuleClasspathEntry {
                path: bad.display().to_string(),
                ..Default::default()
            }];
            let s = sanitize_capsule(&capsule_with(l), &p);
            assert!(s.report.is_blocked(), "expected blocked for {}", bad.display());
            assert_eq!(decision(&s.report, "testLaunches[0].classpath[0]").action, TrustAction::Blocked);
        }

        let mut l_ok = launch();
        l_ok.classpath = vec![
            CapsuleClasspathEntry { path: gradle_modules_ok.display().to_string(), ..Default::default() },
            CapsuleClasspathEntry { path: rewind_home_ok.display().to_string(), ..Default::default() },
        ];
        let s_ok = sanitize_capsule(&capsule_with(l_ok), &p);
        assert!(!s_ok.report.is_blocked());
        assert_eq!(s_ok.report.accepted_classpath_entries, 2);
    }

    #[cfg(unix)]
    #[test]
    fn workspace_symlinks_are_stored_in_canonical_form() {
        let fx = fixture();
        let real_dir = fx.ws.join("real-dir");
        fs::create_dir_all(&real_dir).unwrap();
        let real_jar = real_dir.join("sub.jar");
        fs::write(&real_jar, b"jar").unwrap();

        let link_dir = fx.ws.join("link-dir");
        let link_jar = fx.ws.join("link.jar");
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
        std::os::unix::fs::symlink(&real_jar, &link_jar).unwrap();

        let p = policy(&fx, TrustOptions::default());
        let mut l = launch();
        l.working_dir = Some(link_dir.display().to_string());
        l.classpath = vec![CapsuleClasspathEntry {
            path: link_jar.display().to_string(),
            ..Default::default()
        }];

        let s = sanitize_capsule(&capsule_with(l), &p);
        assert!(!s.report.is_blocked());
        assert_eq!(
            s.capsule.test_launches[0].working_dir.as_deref(),
            Some(real_dir.to_str().unwrap())
        );
        assert_eq!(
            s.capsule.test_launches[0].classpath[0].path,
            real_jar.to_str().unwrap()
        );
    }
}
