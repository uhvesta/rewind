use anyhow::{bail, Context, Result};
use clap::{Args, ValueEnum};
use std::env;
use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

include!(concat!(env!("OUT_DIR"), "/embedded_gradle_jars.rs"));

pub const SKILL_REWIND_DEBUG: &str = include_str!("../../../skills/rewind-debug/SKILL.md");
pub const SKILL_REWIND_GRADLE_BUILD: &str =
    include_str!("../../../skills/rewind-gradle-build/SKILL.md");
pub const SKILL_REWIND_REPRO: &str = include_str!("../../../skills/rewind-repro/SKILL.md");
pub const SKILL_REWIND_BOUNDARY: &str =
    include_str!("../../../skills/rewind-boundary/SKILL.md");

pub const ANTIGRAVITY_PLUGIN_JSON: &str =
    include_str!("../../../.agents/plugins/rewind/plugin.json");
pub const ANTIGRAVITY_MCP_CONFIG: &str =
    include_str!("../../../.agents/plugins/rewind/mcp_config.json");
pub const ANTIGRAVITY_RULES_MD: &str =
    include_str!("../../../.agents/plugins/rewind/rules/AGENTS.md");

pub const COPILOT_PLUGIN_JSON: &str = include_str!("../../../plugins/copilot/plugin.json");
pub const COPILOT_MCP_JSON: &str = include_str!("../../../plugins/copilot/mcp.json");
pub const COPILOT_AGENT_MD: &str =
    include_str!("../../../plugins/copilot/com.github.copilot/agents/rewind.agent.md");

pub const CLAUDE_PLUGIN_JSON: &str = include_str!("../../../.claude-plugin/plugin.json");
pub const CLAUDE_MCP_JSON: &str = include_str!("../../../.mcp.json");
pub const CLAUDE_MD: &str = include_str!("../../../CLAUDE.md");

pub const GRADLE_INIT_KTS: &str =
    include_str!("../../../java/rewind-gradle-plugin/src/main/resources/rewind-init.gradle.kts");
pub const GRADLE_PROFILE_INIT_KTS: &str = include_str!(
    "../../../java/rewind-gradle-plugin/src/main/resources/rewind-profile-init.gradle.kts"
);
pub const GRADLE_DIAGNOSE_INIT_KTS: &str = include_str!(
    "../../../java/rewind-diagnose-plugin/src/main/resources/rewind-diagnose-init.gradle.kts"
);

pub const NON_TTY_REFUSAL_MSG: &str =
    "rewind install-skills must be run interactively by a human in a terminal (refusing non-TTY / agent invocation).";

pub const BLOCKED_ENV_VARS: &[&str] = &[
    "CI",
    "CLAUDECODE",
    "ANTIGRAVITY_AGENT",
    "COPILOT_AGENT",
    "REWIND_NON_INTERACTIVE",
];

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub enum SkillTarget {
    #[default]
    All,
    Copilot,
    Claude,
    Antigravity,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum SkillFilter {
    Debug,
    Gradle,
    Repro,
    Boundary,
}

#[derive(Clone, Debug, Args)]
pub struct InstallSkillsArgs {
    /// Target agent plugin host(s) to install into.
    #[arg(long, value_enum, default_value_t = SkillTarget::All)]
    pub target: SkillTarget,

    /// Skip installing the `rewind-gradle-build` skill and skip Gradle plugin JARs/init scripts.
    #[arg(long)]
    pub without_gradle: bool,

    /// Also extract embedded Gradle plugin JARs and init scripts to `~/.rewind/`.
    #[arg(long)]
    pub with_gradle: bool,

    /// Install only a single skill (`debug`, `gradle`, `repro`, or `boundary`).
    #[arg(long, value_enum)]
    pub only: Option<SkillFilter>,
}

#[derive(Clone, Debug, Args)]
pub struct UninstallSkillsArgs {
    /// Target agent plugin host(s) to uninstall from.
    #[arg(long, value_enum, default_value_t = SkillTarget::All)]
    pub target: SkillTarget,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub enum ProfileTier {
    #[default]
    Tier0,
    Tier1,
    Tier2,
}

impl ProfileTier {
    pub fn as_str(&self) -> &'static str {
        match self {
            ProfileTier::Tier0 => "tier0",
            ProfileTier::Tier1 => "tier1",
            ProfileTier::Tier2 => "tier2",
        }
    }
}

#[derive(Clone, Debug, Args)]
pub struct InstallGradleArgs {
    /// Target directory for `lib/` JARs and `gradle/` init scripts (defaults to `~/.rewind`).
    #[arg(long, value_name = "PATH")]
    pub dir: Option<PathBuf>,

    /// Also extract the artifacts and install the always-on Gradle profiler init script into
    /// `<GRADLE_USER_HOME>/init.d/`. Mutually exclusive with `--uninstall` and `--status`.
    #[arg(long)]
    pub always_on: bool,

    /// Default profiling tier embedded into the always-on init script (`tier0`, `tier1`, or `tier2`).
    /// Only meaningful with `--always-on`.
    #[arg(long, value_enum, default_value_t = ProfileTier::Tier0, conflicts_with_all = ["uninstall", "status"])]
    pub profile_tier: ProfileTier,

    /// Remove only the always-on Gradle profiler init script from `<GRADLE_USER_HOME>/init.d/`
    /// (the extracted artifacts under `--dir` are kept). Mutually exclusive with `--always-on` and `--status`.
    #[arg(long, conflicts_with = "always_on")]
    pub uninstall: bool,

    /// Read-only: report whether the always-on init script is installed (path, tier, plugin jar,
    /// whether it is current) and whether the artifacts under `--dir` exist and match this binary.
    /// Always exits 0. Mutually exclusive with `--always-on` and `--uninstall`.
    #[arg(long, conflicts_with_all = ["always_on", "uninstall"])]
    pub status: bool,

    /// Override Gradle user home directory (defaults to `$GRADLE_USER_HOME` or `~/.gradle`).
    #[arg(long, value_name = "PATH")]
    pub gradle_user_home: Option<PathBuf>,

    /// Emit machine-readable JSON (install, `--always-on`, `--uninstall` and `--status`) including `"next"` pointers.
    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SkillSelection {
    pub include_debug: bool,
    pub include_gradle_skill: bool,
    pub include_repro: bool,
    pub include_boundary: bool,
    pub include_gradle_bundle: bool,
}

impl SkillSelection {
    pub fn from_args(args: &InstallSkillsArgs) -> Self {
        let include_debug = matches!(args.only, Some(SkillFilter::Debug) | None);
        let include_gradle_skill = if args.without_gradle {
            false
        } else {
            matches!(args.only, Some(SkillFilter::Gradle) | None)
        };
        let include_repro = matches!(args.only, Some(SkillFilter::Repro) | None);
        let include_boundary = matches!(args.only, Some(SkillFilter::Boundary) | None);
        let include_gradle_bundle = args.with_gradle && !args.without_gradle;
        Self {
            include_debug,
            include_gradle_skill,
            include_repro,
            include_boundary,
            include_gradle_bundle,
        }
    }
}

pub fn check_human_interactive() -> Result<()> {
    let is_tty = io::stdin().is_terminal();
    check_human_interactive_with(is_tty, |k| env::var(k).ok())
}

pub fn check_human_interactive_with<F>(is_tty: bool, get_env: F) -> Result<()>
where
    F: Fn(&str) -> Option<String>,
{
    if !is_tty {
        bail!("{NON_TTY_REFUSAL_MSG}");
    }
    for var in BLOCKED_ENV_VARS {
        if let Some(val) = get_env(var) {
            if !val.trim().is_empty() {
                bail!("{NON_TTY_REFUSAL_MSG} (blocked env var {var} is set)");
            }
        }
    }
    Ok(())
}

pub fn resolve_home_dir() -> Result<PathBuf> {
    env::var("HOME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var("USERPROFILE")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        })
        .context("could not determine HOME directory")
}

pub fn resolve_default_gradle_dir(dir_override: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = dir_override {
        return Ok(p.to_path_buf());
    }
    if let Ok(rh) = env::var("REWIND_HOME") {
        let trimmed = rh.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    Ok(resolve_home_dir()?.join(".rewind"))
}

pub fn resolve_gradle_user_home(override_dir: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = override_dir {
        return Ok(p.to_path_buf());
    }
    if let Ok(guh) = env::var("GRADLE_USER_HOME") {
        let trimmed = guh.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    Ok(resolve_home_dir()?.join(".gradle"))
}

fn escape_kotlin_string(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '$' => out.push_str("\\$"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out
}

pub fn render_always_on_init_script(plugin_dir: &Path, profile_tier: ProfileTier) -> String {
    let plugin_jar = plugin_dir.join("lib").join("rewind-gradle-plugin.jar");
    let escaped_jar = escape_kotlin_string(&plugin_jar.to_string_lossy());
    let plugin_jar_anchor = "        val pluginJarProp = System.getProperty(\"rewind.pluginJar\")";
    let plugin_jar_fallback = format!(
        "        if (System.getProperty(\"rewind.pluginJar\").isNullOrBlank() &&\n\
             \x20           runCatching {{ gradle.startParameter.systemPropertiesArgs[\"rewind.pluginJar\"] }}.getOrNull().isNullOrBlank() &&\n\
             \x20           runCatching {{ gradle.startParameter.projectProperties[\"rewind.pluginJar\"] }}.getOrNull().isNullOrBlank() &&\n\
             \x20           System.getenv(\"REWIND_PLUGIN_JAR\").isNullOrBlank()\n\
             \x20       ) {{\n\
             \x20           val defaultPluginJar = File(\"{escaped_jar}\")\n\
             \x20           if (defaultPluginJar.isFile) {{\n\
             \x20               System.setProperty(\"rewind.pluginJar\", defaultPluginJar.absolutePath)\n\
             \x20           }}\n\
             \x20       }}\n\
             {plugin_jar_anchor}"
    );

    let mut script = GRADLE_PROFILE_INIT_KTS.replacen(plugin_jar_anchor, &plugin_jar_fallback, 1);

    if profile_tier != ProfileTier::Tier0 {
        let tier_str = profile_tier.as_str();
        let apply_anchor =
            "                    if (!isProfileOffValue(propVal) && !plugins.hasPlugin(profilePluginClass)) {";
        let tier_fallback = format!(
            "                    if (System.getProperty(\"rewind.profileTier\").isNullOrBlank() &&\n\
             \x20                       providers.gradleProperty(\"rewind.profileTier\").orNull.isNullOrBlank() &&\n\
             \x20                       runCatching {{ gradle.startParameter.projectProperties[\"rewind.profileTier\"] }}.getOrNull().isNullOrBlank() &&\n\
             \x20                       runCatching {{ gradle.startParameter.systemPropertiesArgs[\"rewind.profileTier\"] }}.getOrNull().isNullOrBlank() &&\n\
             \x20                       providers.environmentVariable(\"REWIND_PROFILE_TIER\").orNull.isNullOrBlank() &&\n\
             \x20                       System.getenv(\"REWIND_PROFILE_TIER\").isNullOrBlank()\n\
             \x20                   ) {{\n\
             \x20                       System.setProperty(\"rewind.profileTier\", \"{tier_str}\")\n\
             \x20                   }}\n\
             {apply_anchor}"
        );
        script = script.replacen(apply_anchor, &tier_fallback, 1);
    }

    script
}

pub fn install_always_on_gradle_init(
    plugin_dir: &Path,
    gradle_user_home: &Path,
    profile_tier: ProfileTier,
) -> Result<PathBuf> {
    let init_d = gradle_user_home.join("init.d");
    fs::create_dir_all(&init_d)
        .with_context(|| format!("failed to create {}", init_d.display()))?;
    let dest = init_d.join("rewind-profile-init.gradle.kts");
    let rendered = render_always_on_init_script(plugin_dir, profile_tier);
    fs::write(&dest, rendered)
        .with_context(|| format!("failed to write {}", dest.display()))?;
    Ok(dest)
}

pub fn uninstall_always_on_gradle_init(gradle_user_home: &Path) -> Result<Option<PathBuf>> {
    let dest = gradle_user_home
        .join("init.d")
        .join("rewind-profile-init.gradle.kts");
    if dest.exists() {
        fs::remove_file(&dest)
            .with_context(|| format!("failed to remove {}", dest.display()))?;
        Ok(Some(dest))
    } else {
        Ok(None)
    }
}

pub fn target_plugin_roots(target: SkillTarget, home_dir: &Path) -> Vec<(&'static str, PathBuf)> {
    match target {
        SkillTarget::Antigravity => {
            vec![(
                "antigravity",
                home_dir.join(".gemini/config/plugins/rewind"),
            )]
        }
        SkillTarget::Copilot => {
            vec![(
                "copilot",
                home_dir.join(".copilot/installed-plugins/rewind"),
            )]
        }
        SkillTarget::Claude => {
            vec![("claude", home_dir.join(".claude/plugins/rewind"))]
        }
        SkillTarget::All => vec![
            (
                "antigravity",
                home_dir.join(".gemini/config/plugins/rewind"),
            ),
            (
                "copilot",
                home_dir.join(".copilot/installed-plugins/rewind"),
            ),
            ("claude", home_dir.join(".claude/plugins/rewind")),
        ],
    }
}

pub fn planned_plugin_files(
    target: SkillTarget,
    home_dir: &Path,
    selection: SkillSelection,
) -> Vec<(PathBuf, &'static str)> {
    let mut files = Vec::new();
    for (host, root) in target_plugin_roots(target, home_dir) {
        match host {
            "antigravity" => {
                files.push((root.join("plugin.json"), ANTIGRAVITY_PLUGIN_JSON));
                files.push((root.join("mcp_config.json"), ANTIGRAVITY_MCP_CONFIG));
                files.push((root.join("rules/AGENTS.md"), ANTIGRAVITY_RULES_MD));
            }
            "copilot" => {
                files.push((root.join("plugin.json"), COPILOT_PLUGIN_JSON));
                files.push((root.join("mcp.json"), COPILOT_MCP_JSON));
                files.push((
                    root.join("com.github.copilot/agents/rewind.agent.md"),
                    COPILOT_AGENT_MD,
                ));
            }
            "claude" => {
                files.push((root.join(".claude-plugin/plugin.json"), CLAUDE_PLUGIN_JSON));
                files.push((root.join(".mcp.json"), CLAUDE_MCP_JSON));
                files.push((root.join("CLAUDE.md"), CLAUDE_MD));
            }
            _ => {}
        }

        if selection.include_debug {
            files.push((
                root.join("skills/rewind-debug/SKILL.md"),
                SKILL_REWIND_DEBUG,
            ));
        }
        if selection.include_gradle_skill {
            files.push((
                root.join("skills/rewind-gradle-build/SKILL.md"),
                SKILL_REWIND_GRADLE_BUILD,
            ));
        }
        if selection.include_repro {
            files.push((
                root.join("skills/rewind-repro/SKILL.md"),
                SKILL_REWIND_REPRO,
            ));
        }
        if selection.include_boundary {
            files.push((
                root.join("skills/rewind-boundary/SKILL.md"),
                SKILL_REWIND_BOUNDARY,
            ));
        }
    }
    files
}

/// Written into each plugin root: the root-relative paths of the files Rewind installed there,
/// one per line. Uninstall and reinstall only ever remove these.
pub const PLUGIN_MANIFEST_NAME: &str = ".rewind-manifest";

/// Points at which `install_plugins_to_home_with` consults its fault hook (tests inject I/O
/// failures here).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PluginInstallStep {
    StageFile,
    Swap,
}

/// Root-relative path with only normal components (no `..`, no absolute prefix).
fn safe_rel_path(raw: &str) -> Option<PathBuf> {
    let p = PathBuf::from(raw.trim());
    let ok = !p.as_os_str().is_empty()
        && p.components().all(|c| matches!(c, std::path::Component::Normal(_)));
    ok.then_some(p)
}

/// Files Rewind owns under `root`: its manifest, or for installs that predate the manifest, every
/// file any selection of the embedded bundle could have written there.
fn rewind_owned_files(root: &Path, home_dir: &Path) -> Result<Vec<PathBuf>> {
    let manifest = root.join(PLUGIN_MANIFEST_NAME);
    if manifest.is_file() {
        let raw = fs::read_to_string(&manifest)
            .with_context(|| format!("failed to read {}", manifest.display()))?;
        return Ok(raw.lines().filter_map(safe_rel_path).collect());
    }
    let every_skill = SkillSelection {
        include_debug: true,
        include_gradle_skill: true,
        include_repro: true,
        include_boundary: true,
        include_gradle_bundle: false,
    };
    Ok(planned_plugin_files(SkillTarget::All, home_dir, every_skill)
        .into_iter()
        .filter_map(|(p, _)| p.strip_prefix(root).ok().map(Path::to_path_buf))
        .collect())
}

/// Every non-directory entry under `dir` (symlinks are not followed), relative to `dir`.
fn list_files_rel(dir: &Path) -> Result<Vec<PathBuf>> {
    fn walk(base: &Path, rel: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
        let here = base.join(rel);
        for entry in fs::read_dir(&here).with_context(|| format!("failed to read {}", here.display()))? {
            let entry = entry?;
            let child = rel.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                walk(base, &child, out)?;
            } else {
                out.push(child);
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    if dir.is_dir() {
        walk(dir, Path::new(""), &mut out)?;
    }
    Ok(out)
}

/// Removes empty directories below and including `dir`; returns true when `dir` itself was removed.
fn prune_empty_dirs(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            prune_empty_dirs(&entry.path());
        }
    }
    fs::remove_dir(dir).is_ok()
}

fn copy_entry(src: &Path, dest: &Path) -> Result<()> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }
    let meta = fs::symlink_metadata(src)?;
    #[cfg(unix)]
    if meta.file_type().is_symlink() {
        std::os::unix::fs::symlink(fs::read_link(src)?, dest)
            .with_context(|| format!("failed to copy link {}", src.display()))?;
        return Ok(());
    }
    if meta.is_file() {
        fs::copy(src, dest).with_context(|| format!("failed to copy {}", src.display()))?;
    }
    Ok(())
}

/// Builds the complete new bundle for one plugin root in `staging`: the user's own files carried
/// over from the current install, the selected Rewind files, and the manifest; then reads every
/// Rewind file back to validate it.
fn stage_plugin_root(
    root: &Path,
    staging: &Path,
    files: &[(PathBuf, &'static str)],
    home_dir: &Path,
    fault: &mut dyn FnMut(PluginInstallStep, &Path) -> Result<()>,
) -> Result<()> {
    if fs::symlink_metadata(staging).is_ok() {
        fs::remove_dir_all(staging)
            .with_context(|| format!("failed to clear {}", staging.display()))?;
    }
    fs::create_dir_all(staging).with_context(|| format!("failed to create {}", staging.display()))?;
    if root.is_dir() {
        let owned = rewind_owned_files(root, home_dir)?;
        for rel in list_files_rel(root)? {
            if rel != Path::new(PLUGIN_MANIFEST_NAME) && !owned.contains(&rel) {
                copy_entry(&root.join(&rel), &staging.join(&rel))?;
            }
        }
    }
    let mut manifest = String::new();
    for (path, content) in files {
        let rel = path.strip_prefix(root).with_context(|| {
            format!("{} is outside plugin root {}", path.display(), root.display())
        })?;
        let dest = staging.join(rel);
        fault(PluginInstallStep::StageFile, &dest)?;
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create directory {}", parent.display()))?;
        }
        fs::write(&dest, content).with_context(|| format!("failed to write {}", dest.display()))?;
        manifest.push_str(&rel.to_string_lossy().replace('\\', "/"));
        manifest.push('\n');
    }
    let manifest_path = staging.join(PLUGIN_MANIFEST_NAME);
    fs::write(&manifest_path, &manifest)
        .with_context(|| format!("failed to write {}", manifest_path.display()))?;
    for (path, content) in files {
        let dest = staging.join(path.strip_prefix(root)?);
        let actual = fs::read(&dest).with_context(|| format!("failed to verify {}", dest.display()))?;
        if actual != content.as_bytes() {
            bail!("staged file {} does not match the embedded bundle", dest.display());
        }
    }
    Ok(())
}

/// Moves the current `root` (if any) to `old` and `staging` into `root`, putting `old` back if the
/// second rename fails. Returns where the previous root now lives.
fn swap_plugin_root(root: &Path, staging: &Path, old: PathBuf) -> Result<Option<PathBuf>> {
    let had_old = fs::symlink_metadata(root).is_ok();
    if had_old {
        if fs::symlink_metadata(&old).is_ok() {
            fs::remove_dir_all(&old)
                .with_context(|| format!("failed to clear {}", old.display()))?;
        }
        fs::rename(root, &old)
            .with_context(|| format!("failed to move {} aside", root.display()))?;
    }
    if let Err(err) = fs::rename(staging, root) {
        if had_old {
            let _ = fs::rename(&old, root);
        }
        return Err(err)
            .with_context(|| format!("failed to move new bundle into {}", root.display()));
    }
    Ok(had_old.then_some(old))
}

/// Installs the selected bundle into each targeted `rewind` plugin root without ever leaving a
/// root half-written: every root is staged completely in a sibling directory and validated, then
/// swapped in (old root renamed aside, new renamed in, old removed). Any failure, including a
/// failed Gradle bundle, leaves every previous install exactly as it was. Files Rewind did not
/// install (not in the previous manifest) are carried over; sibling plugins are never touched.
pub fn install_plugins_to_home(
    target: SkillTarget,
    home_dir: &Path,
    selection: SkillSelection,
) -> Result<Vec<PathBuf>> {
    install_plugins_to_home_with(target, home_dir, selection, &mut |_, _| Ok(()))
}

pub fn install_plugins_to_home_with(
    target: SkillTarget,
    home_dir: &Path,
    selection: SkillSelection,
    fault: &mut dyn FnMut(PluginInstallStep, &Path) -> Result<()>,
) -> Result<Vec<PathBuf>> {
    let roots = target_plugin_roots(target, home_dir);
    let files = planned_plugin_files(target, home_dir, selection);
    let pid = std::process::id();
    let sibling = |root: &Path, tag: &str| {
        let name = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        root.with_file_name(format!(".{name}.{tag}-{pid}"))
    };

    // 1. Stage and validate every root; nothing live is touched yet.
    let mut staged: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut result: Result<()> = Ok(());
    for (_, root) in &roots {
        let staging = sibling(root.as_path(), "staging");
        staged.push((root.clone(), staging.clone()));
        let root_files: Vec<(PathBuf, &'static str)> =
            files.iter().filter(|(p, _)| p.starts_with(root)).cloned().collect();
        if let Err(err) = stage_plugin_root(root, &staging, &root_files, home_dir, &mut *fault) {
            result = Err(err);
            break;
        }
    }
    let mut written: Vec<PathBuf> = files.iter().map(|(p, _)| p.clone()).collect();
    if result.is_ok() && selection.include_gradle_bundle {
        match install_gradle_to_dir(&home_dir.join(".rewind")) {
            Ok(gradle_written) => written.extend(gradle_written),
            Err(err) => result = Err(err),
        }
    }
    if let Err(err) = result {
        for (_, staging) in &staged {
            let _ = fs::remove_dir_all(staging);
        }
        return Err(err.context("plugin install aborted; previous install left unchanged"));
    }

    // 2. Swap each root in; roll every swapped root back if any step fails.
    let mut swapped: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
    let mut swap_err = None;
    for (root, staging) in &staged {
        let old = sibling(root.as_path(), "old");
        let step = fault(PluginInstallStep::Swap, root)
            .and_then(|()| swap_plugin_root(root, staging, old));
        match step {
            Ok(old) => swapped.push((root.clone(), old)),
            Err(err) => {
                swap_err = Some(err);
                break;
            }
        }
    }
    if let Some(err) = swap_err {
        for (root, old) in swapped.iter().rev() {
            let _ = fs::remove_dir_all(root);
            if let Some(old) = old {
                let _ = fs::rename(old, root);
            }
        }
        for (_, staging) in &staged {
            let _ = fs::remove_dir_all(staging);
        }
        return Err(err.context("plugin install rolled back; previous install restored"));
    }
    for (_, old) in &swapped {
        if let Some(old) = old {
            let _ = fs::remove_dir_all(old);
        }
    }
    Ok(written)
}

/// What uninstall did to one plugin root.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PluginUninstallOutcome {
    pub root: PathBuf,
    pub removed: Vec<PathBuf>,
    /// Files Rewind did not install, left in place (the root survives when this is non-empty).
    pub kept: Vec<PathBuf>,
    pub root_removed: bool,
}

/// Removes only the files Rewind installed (per the root's manifest, or the embedded bundle's file
/// list for older installs) and then any directory left empty; everything else stays.
pub fn uninstall_plugins_from_home(
    target: SkillTarget,
    home_dir: &Path,
) -> Result<Vec<PluginUninstallOutcome>> {
    let mut outcomes = Vec::new();
    for (_, root) in target_plugin_roots(target, home_dir) {
        if !root.is_dir() {
            continue;
        }
        let mut owned = rewind_owned_files(&root, home_dir)?;
        owned.push(PathBuf::from(PLUGIN_MANIFEST_NAME));
        let mut removed = Vec::new();
        for rel in &owned {
            let path = root.join(rel);
            if fs::symlink_metadata(&path).is_ok_and(|m| !m.is_dir()) {
                fs::remove_file(&path)
                    .with_context(|| format!("failed to remove {}", path.display()))?;
                removed.push(path);
            }
        }
        let root_removed = prune_empty_dirs(&root);
        let kept = list_files_rel(&root)?.into_iter().map(|rel| root.join(rel)).collect();
        outcomes.push(PluginUninstallOutcome { root, removed, kept, root_removed });
    }
    Ok(outcomes)
}

fn find_fallback_jar(workspace_rel: &str, lib_name: &str) -> Option<Vec<u8>> {
    let mut roots = Vec::new();
    if let Ok(cwd) = env::current_dir() {
        roots.push(cwd);
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(p) = exe.parent() {
            roots.push(p.to_path_buf());
        }
    }
    for root in roots {
        let mut cur = Some(root.as_path());
        while let Some(dir) = cur {
            let cand = dir.join(workspace_rel);
            if cand.is_file() {
                if let Ok(bytes) = fs::read(&cand) {
                    return Some(bytes);
                }
            }
            let lib_cand = dir.join("lib").join(lib_name);
            if lib_cand.is_file() {
                if let Ok(bytes) = fs::read(&lib_cand) {
                    return Some(bytes);
                }
            }
            cur = dir.parent();
        }
    }
    None
}

pub fn install_gradle_to_dir(target_dir: &Path) -> Result<Vec<PathBuf>> {
    let lib_dir = target_dir.join("lib");
    let gradle_dir = target_dir.join("gradle");
    fs::create_dir_all(&lib_dir)
        .with_context(|| format!("failed to create {}", lib_dir.display()))?;
    fs::create_dir_all(&gradle_dir)
        .with_context(|| format!("failed to create {}", gradle_dir.display()))?;

    let mut written = Vec::new();

    let init_path = gradle_dir.join("rewind-init.gradle.kts");
    fs::write(&init_path, GRADLE_INIT_KTS)
        .with_context(|| format!("failed to write {}", init_path.display()))?;
    written.push(init_path);

    let diag_init_path = gradle_dir.join("rewind-diagnose-init.gradle.kts");
    fs::write(&diag_init_path, GRADLE_DIAGNOSE_INIT_KTS)
        .with_context(|| format!("failed to write {}", diag_init_path.display()))?;
    written.push(diag_init_path);

    let profile_init_path = gradle_dir.join("rewind-profile-init.gradle.kts");
    fs::write(&profile_init_path, GRADLE_PROFILE_INIT_KTS)
        .with_context(|| format!("failed to write {}", profile_init_path.display()))?;
    written.push(profile_init_path);

    let jar_specs: [(&[u8], &str, &str); 3] = [
        (
            EMBEDDED_AGENT_JAR,
            "java/rewind-agent/build/libs/rewind-agent-all.jar",
            "rewind-agent-all.jar",
        ),
        (
            EMBEDDED_GRADLE_PLUGIN_JAR,
            "java/rewind-gradle-plugin/build/libs/rewind-gradle-plugin-0.1.0.jar",
            "rewind-gradle-plugin.jar",
        ),
        (
            EMBEDDED_DIAGNOSE_PLUGIN_JAR,
            "java/rewind-diagnose-plugin/build/libs/rewind-diagnose-plugin-0.1.0.jar",
            "rewind-diagnose-plugin.jar",
        ),
    ];

    for (embedded, workspace_rel, out_name) in jar_specs {
        let dest = lib_dir.join(out_name);
        if !embedded.is_empty() {
            fs::write(&dest, embedded)
                .with_context(|| format!("failed to write {}", dest.display()))?;
            written.push(dest);
        } else if let Some(bytes) = find_fallback_jar(workspace_rel, out_name) {
            fs::write(&dest, bytes)
                .with_context(|| format!("failed to write {}", dest.display()))?;
            written.push(dest);
        } else {
            bail!(
                "{out_name} is not embedded in this binary and was not found in {workspace_rel}; build with `(cd java && ./gradlew build shadowJar)` first"
            );
        }
    }

    Ok(written)
}

/// File name of the always-on init script under `<GRADLE_USER_HOME>/init.d/`.
pub const ALWAYS_ON_INIT_SCRIPT_NAME: &str = "rewind-profile-init.gradle.kts";

/// Artifacts `install_gradle_to_dir` writes, relative to `--dir`, with the bytes this binary would
/// write (`None` when the jar is not embedded, so it cannot be compared).
pub fn expected_gradle_artifacts() -> Vec<(PathBuf, Option<&'static [u8]>)> {
    let jar = |b: &'static [u8]| if b.is_empty() { None } else { Some(b) };
    vec![
        (PathBuf::from("gradle/rewind-init.gradle.kts"), Some(GRADLE_INIT_KTS.as_bytes())),
        (
            PathBuf::from("gradle/rewind-diagnose-init.gradle.kts"),
            Some(GRADLE_DIAGNOSE_INIT_KTS.as_bytes()),
        ),
        (
            PathBuf::from("gradle/rewind-profile-init.gradle.kts"),
            Some(GRADLE_PROFILE_INIT_KTS.as_bytes()),
        ),
        (PathBuf::from("lib/rewind-agent-all.jar"), jar(EMBEDDED_AGENT_JAR)),
        (PathBuf::from("lib/rewind-gradle-plugin.jar"), jar(EMBEDDED_GRADLE_PLUGIN_JAR)),
        (PathBuf::from("lib/rewind-diagnose-plugin.jar"), jar(EMBEDDED_DIAGNOSE_PLUGIN_JAR)),
    ]
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GradleArtifactState {
    pub path: PathBuf,
    /// `current`, `stale` (differs from this binary), `missing`, or `unverified` (jar not embedded).
    pub state: &'static str,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GradleInstallStatus {
    /// The always-on init script exists in `<gradleUserHome>/init.d/`.
    pub installed: bool,
    pub init_script_path: PathBuf,
    pub profile_tier: Option<String>,
    /// Plugin jar the installed init script falls back to.
    pub plugin_jar: Option<PathBuf>,
    /// The installed init script equals what this binary renders for its plugin jar and tier.
    pub init_script_current: Option<bool>,
    pub gradle_user_home: PathBuf,
    pub dir: PathBuf,
    /// Every artifact exists under `dir`.
    pub artifacts_installed: bool,
    /// Every artifact exists and none is stale (unverifiable jars count as current).
    pub artifacts_current: bool,
    pub artifacts: Vec<GradleArtifactState>,
}

pub fn gradle_artifact_states(
    dir: &Path,
    expected: &[(PathBuf, Option<&[u8]>)],
) -> Vec<GradleArtifactState> {
    expected
        .iter()
        .map(|(rel, bytes)| {
            let path = dir.join(rel);
            let state = match (fs::metadata(&path), bytes) {
                (Ok(m), _) if !m.is_file() => "missing",
                (Err(_), _) => "missing",
                (Ok(_), None) => "unverified",
                (Ok(m), Some(b)) if m.len() != b.len() as u64 => "stale",
                (Ok(_), Some(b)) => match fs::read(&path) {
                    Ok(actual) if actual == *b => "current",
                    _ => "stale",
                },
            };
            GradleArtifactState { path, state }
        })
        .collect()
}

fn unescape_kotlin_string(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some(other) => out.push(other),
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Plugin jar and tier baked into an always-on init script by `render_always_on_init_script`.
fn parse_always_on_init_script(script: &str) -> (Option<PathBuf>, String) {
    let plugin_jar = script.split_once("val defaultPluginJar = File(\"").and_then(|(_, rest)| {
        // The escaped path never contains an unescaped `"`; stop at the first one.
        let mut end = None;
        let bytes = rest.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            match bytes[i] {
                b'\\' => i += 2,
                b'"' => {
                    end = Some(i);
                    break;
                }
                _ => i += 1,
            }
        }
        end.map(|e| PathBuf::from(unescape_kotlin_string(&rest[..e])))
    });
    let tier = script
        .split_once("System.setProperty(\"rewind.profileTier\", \"")
        .and_then(|(_, rest)| rest.split_once('"').map(|(t, _)| t.to_string()))
        .unwrap_or_else(|| ProfileTier::Tier0.as_str().to_string());
    (plugin_jar, tier)
}

/// Read-only state of `install-gradle` in `dir` and `gradle_user_home`.
pub fn gradle_install_status(dir: &Path, gradle_user_home: &Path) -> Result<GradleInstallStatus> {
    let init_script_path = gradle_user_home.join("init.d").join(ALWAYS_ON_INIT_SCRIPT_NAME);
    let (installed, profile_tier, plugin_jar, init_script_current) = if init_script_path.is_file() {
        let script = fs::read_to_string(&init_script_path)
            .with_context(|| format!("failed to read {}", init_script_path.display()))?;
        let (plugin_jar, tier) = parse_always_on_init_script(&script);
        let current = match (&plugin_jar, <ProfileTier as ValueEnum>::from_str(&tier, true)) {
            (Some(jar), Ok(t)) => jar
                .parent()
                .and_then(Path::parent)
                .map(|plugin_dir| render_always_on_init_script(plugin_dir, t) == script),
            _ => Some(false),
        };
        (true, Some(tier), plugin_jar, current)
    } else {
        (false, None, None, None)
    };
    let artifacts = gradle_artifact_states(dir, &expected_gradle_artifacts());
    Ok(GradleInstallStatus {
        installed,
        init_script_path,
        profile_tier,
        plugin_jar,
        init_script_current,
        gradle_user_home: gradle_user_home.to_path_buf(),
        dir: dir.to_path_buf(),
        artifacts_installed: artifacts.iter().all(|a| a.state != "missing"),
        artifacts_current: artifacts.iter().all(|a| a.state == "current" || a.state == "unverified"),
        artifacts,
    })
}

/// Cache root for `check-build`'s extracted init script: `<REWIND_HOME or ~/.rewind or
/// $TMPDIR/rewind>/cache/gradle-init` (never `~/.gradle`).
pub fn default_gradle_init_cache_root() -> PathBuf {
    env::var_os("REWIND_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".rewind"))
        })
        .unwrap_or_else(|| env::temp_dir().join("rewind"))
        .join("cache")
        .join("gradle-init")
}

/// Extract this binary's embedded `rewind-init.gradle.kts`, `dev.rewind.jvm` plugin jar and agent jar
/// into a content-addressed directory under `cache_root` and return the init script path.
/// `Ok(None)` when the plugin jar is not embedded in this binary.
pub fn materialize_check_build_init_script(cache_root: &Path) -> Result<Option<PathBuf>> {
    materialize_gradle_init_assets(
        cache_root,
        GRADLE_INIT_KTS.as_bytes(),
        EMBEDDED_GRADLE_PLUGIN_JAR,
        EMBEDDED_AGENT_JAR,
    )
}

/// Layout: `<cache_root>/<sha16>/gradle/rewind-init.gradle.kts`, `<sha16>/lib/rewind-gradle-plugin.jar`,
/// `<sha16>/lib/rewind-agent-all.jar`; written to a temporary directory and renamed into place,
/// reused when already present.
fn materialize_gradle_init_assets(
    cache_root: &Path,
    init_kts: &[u8],
    plugin_jar: &[u8],
    agent_jar: &[u8],
) -> Result<Option<PathBuf>> {
    if plugin_jar.is_empty() || init_kts.is_empty() {
        return Ok(None);
    }
    let mut keyed = Vec::with_capacity(init_kts.len() + plugin_jar.len() + agent_jar.len() + 48);
    for part in [init_kts, plugin_jar, agent_jar] {
        keyed.extend_from_slice(&(part.len() as u64).to_le_bytes());
        keyed.extend_from_slice(part);
    }
    let digest = rewind_core::hash::sha256_hex(&keyed);
    let key = &digest[..digest.len().min(16)];
    let target = cache_root.join(key);
    let script_rel = Path::new("gradle").join("rewind-init.gradle.kts");
    let plugin_rel = Path::new("lib").join("rewind-gradle-plugin.jar");
    let complete = |dir: &Path| {
        fs::metadata(dir.join(&script_rel)).is_ok_and(|m| m.len() == init_kts.len() as u64)
            && fs::metadata(dir.join(&plugin_rel)).is_ok_and(|m| m.len() == plugin_jar.len() as u64)
    };
    if complete(&target) {
        return Ok(Some(target.join(&script_rel)));
    }
    fs::create_dir_all(cache_root)
        .with_context(|| format!("failed to create {}", cache_root.display()))?;
    let tmp = cache_root.join(format!("{key}.{}.tmp", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let write_all = || -> Result<()> {
        fs::create_dir_all(tmp.join("gradle"))?;
        fs::create_dir_all(tmp.join("lib"))?;
        fs::write(tmp.join(&script_rel), init_kts)?;
        fs::write(tmp.join(&plugin_rel), plugin_jar)?;
        if !agent_jar.is_empty() {
            fs::write(tmp.join("lib").join("rewind-agent-all.jar"), agent_jar)?;
        }
        Ok(())
    };
    if let Err(err) = write_all() {
        let _ = fs::remove_dir_all(&tmp);
        return Err(err).with_context(|| format!("failed to write {}", tmp.display()));
    }
    if target.exists() && !complete(&target) {
        let _ = fs::remove_dir_all(&target);
    }
    if let Err(err) = fs::rename(&tmp, &target) {
        let _ = fs::remove_dir_all(&tmp);
        if !complete(&target) {
            return Err(err).with_context(|| format!("failed to move assets to {}", target.display()));
        }
    }
    Ok(Some(target.join(&script_rel)))
}

fn prompt_yes_no() -> Result<bool> {
    print!("Proceed? [y/N]: ");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line)?;
    let answer = line.trim().to_ascii_lowercase();
    Ok(answer == "y" || answer == "yes")
}

fn cli_present(name: &str) -> bool {
    let Some(path_var) = env::var_os("PATH") else {
        return false;
    };
    let bin_name = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    env::split_paths(&path_var).any(|dir| dir.join(&bin_name).is_file())
}

fn register_copilot_plugin(copilot_root: &Path) -> Result<String> {
    use std::process::Command;

    // Remove any previously registered `rewind` plugin so reinstall overwrites cleanly.
    let _ = Command::new("copilot")
        .args(["plugin", "uninstall", "rewind"])
        .output();

    let out = Command::new("copilot")
        .arg("plugin")
        .arg("install")
        .arg(copilot_root)
        .output()
        .context("failed to execute `copilot plugin install`")?;

    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();

    if !out.status.success() {
        bail!(
            "`copilot plugin install {}` failed (exit {:?}): {}{}",
            copilot_root.display(),
            out.status.code(),
            stdout,
            if stderr.is_empty() {
                String::new()
            } else {
                format!("\n{stderr}")
            }
        );
    }

    // Copilot CLI copies the bundle into `~/.copilot/installed-plugins/_direct/rewind-<hash>/`
    // and registers it in its own DB; remove the raw staging dir so there is no stale duplicate.
    if copilot_root.exists() {
        let _ = fs::remove_dir_all(copilot_root);
    }

    Ok(if stdout.is_empty() {
        "Plugin \"rewind\" installed via `copilot plugin install`.".to_string()
    } else {
        stdout
    })
}

fn unregister_copilot_plugin() -> Result<Option<String>> {
    use std::process::Command;

    let out = Command::new("copilot")
        .args(["plugin", "uninstall", "rewind"])
        .output()
        .context("failed to execute `copilot plugin uninstall rewind`")?;

    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if out.status.success() {
        Ok(Some(if stdout.is_empty() {
            "Uninstalled `rewind` via `copilot plugin uninstall rewind`.".to_string()
        } else {
            stdout
        }))
    } else {
        Ok(None)
    }
}

pub fn handle_install_skills(args: &InstallSkillsArgs) -> Result<i32> {
    if let Err(err) = check_human_interactive() {
        eprintln!("{err}");
        return Ok(2);
    }

    let home_dir = resolve_home_dir()?;
    let selection = SkillSelection::from_args(args);
    let planned = planned_plugin_files(args.target, &home_dir, selection);
    let roots = target_plugin_roots(args.target, &home_dir);

    println!("This will stage, validate, then swap in the Rewind bundle for these plugin directories (files you added there are kept; on any failure the previous install is restored):");
    for (host, root) in &roots {
        println!("  [{host}] {}", root.display());
    }
    println!("Files to write:");
    for (path, _) in &planned {
        println!("  {}", path.display());
    }
    if selection.include_gradle_bundle {
        let gradle_dir = home_dir.join(".rewind");
        println!(
            "Gradle JARs and init scripts will also be installed to: {}",
            gradle_dir.display()
        );
    }

    if !prompt_yes_no()? {
        println!("Aborted; nothing written.");
        return Ok(1);
    }

    let written = install_plugins_to_home(args.target, &home_dir, selection)?;
    println!("Installed {} file(s).", written.len());

    if matches!(args.target, SkillTarget::All | SkillTarget::Copilot) {
        let copilot_root = home_dir.join(".copilot/installed-plugins/rewind");
        if cli_present("copilot") {
            let msg = register_copilot_plugin(&copilot_root)?;
            println!("[copilot] {msg}");
        } else {
            println!(
                "Note: `copilot` CLI not found on PATH. Once installed, register the plugin with:\n  copilot plugin install {}",
                copilot_root.display()
            );
        }
    }

    if matches!(args.target, SkillTarget::All | SkillTarget::Claude) && cli_present("claude") {
        let claude_root = home_dir.join(".claude/plugins/rewind");
        println!(
            "Note: `claude` CLI detected. If Claude Code requires a registry entry in installed_plugins.json, run:\n  claude plugin install {}",
            claude_root.display()
        );
    }

    Ok(0)
}

pub fn handle_uninstall_skills(args: &UninstallSkillsArgs) -> Result<i32> {
    if let Err(err) = check_human_interactive() {
        eprintln!("{err}");
        return Ok(2);
    }

    let home_dir = resolve_home_dir()?;
    let roots = target_plugin_roots(args.target, &home_dir);

    println!("This will remove ONLY the files Rewind installed in these plugin directories (other files are kept):");
    for (host, root) in &roots {
        let state = if root.exists() { "exists" } else { "absent" };
        println!("  [{host}] {} ({state})", root.display());
    }
    if matches!(args.target, SkillTarget::All | SkillTarget::Copilot) && cli_present("copilot") {
        println!("  [copilot] `copilot plugin uninstall rewind`");
    }

    if !prompt_yes_no()? {
        println!("Aborted; nothing removed.");
        return Ok(1);
    }

    let mut any_removed = false;
    if matches!(args.target, SkillTarget::All | SkillTarget::Copilot) && cli_present("copilot") {
        if let Some(msg) = unregister_copilot_plugin()? {
            println!("[copilot] {msg}");
            any_removed = true;
        }
    }

    for outcome in uninstall_plugins_from_home(args.target, &home_dir)? {
        if outcome.root_removed {
            println!("Removed {}", outcome.root.display());
        } else {
            println!(
                "Removed {} Rewind file(s) from {}; kept {} file(s) Rewind did not install:",
                outcome.removed.len(),
                outcome.root.display(),
                outcome.kept.len()
            );
            for kept in &outcome.kept {
                println!("  kept: {}", kept.display());
            }
        }
        any_removed |= !outcome.removed.is_empty();
    }
    if !any_removed {
        println!("No installed Rewind plugin directories found.");
    }
    Ok(0)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum GradleInstallOp {
    Extract,
    AlwaysOn,
    Uninstall,
    Status,
}

fn gradle_install_op(args: &InstallGradleArgs) -> Result<GradleInstallOp> {
    let ops = [args.always_on, args.uninstall, args.status];
    if ops.iter().filter(|set| **set).count() > 1 {
        bail!("--always-on, --uninstall and --status are mutually exclusive; pass one operation per invocation");
    }
    Ok(if args.status {
        GradleInstallOp::Status
    } else if args.uninstall {
        GradleInstallOp::Uninstall
    } else if args.always_on {
        GradleInstallOp::AlwaysOn
    } else {
        GradleInstallOp::Extract
    })
}

/// What `install-gradle` prints: `json` (with `next` attached) or `lines` followed by `next:` lines.
#[derive(Clone, Debug)]
pub struct InstallGradleOutcome {
    pub json: serde_json::Value,
    pub lines: Vec<String>,
    pub next: Vec<String>,
}

fn path_flag(name: &str, path: Option<&Path>) -> String {
    path.map(|p| format!(" --{name} {}", crate::pointers::shell_quote_arg(&p.to_string_lossy())))
        .unwrap_or_default()
}

fn format_gradle_status_detail_lines(st: &GradleInstallStatus) -> Vec<String> {
    let mut lines = vec![format!(
        "  init.d script: {}{}",
        st.init_script_path.display(),
        if st.installed { "" } else { " (absent)" }
    )];
    if let Some(jar) = &st.plugin_jar {
        lines.push(format!("  plugin jar: {}", jar.display()));
    }
    lines.push(format!("  artifacts dir: {}", st.dir.display()));
    for a in st.artifacts.iter().filter(|a| a.state != "current") {
        lines.push(format!("  artifact {}: {}", a.state, a.path.display()));
    }
    lines
}

fn gradle_artifacts_label(st: &GradleInstallStatus) -> &'static str {
    if !st.artifacts_installed {
        "missing"
    } else if !st.artifacts_current {
        "stale"
    } else {
        "current"
    }
}

/// Runs one `install-gradle` operation and returns its output without printing it.
pub fn run_install_gradle(args: &InstallGradleArgs) -> Result<InstallGradleOutcome> {
    let op = gradle_install_op(args)?;
    let target_dir = resolve_default_gradle_dir(args.dir.as_deref())?;
    let gradle_user_home = resolve_gradle_user_home(args.gradle_user_home.as_deref())?;
    let dir_flag = path_flag("dir", args.dir.as_deref());
    let guh_flag = path_flag("gradle-user-home", args.gradle_user_home.as_deref());
    let status_cmd = format!("rewind install-gradle --status{dir_flag}{guh_flag}");
    let always_on_cmd = format!("rewind install-gradle --always-on{dir_flag}{guh_flag}");
    let uninstall_cmd = format!("rewind install-gradle --uninstall{guh_flag}");
    let repro_cmd = "rewind repro --last --dir .".to_string();

    if op == GradleInstallOp::Status {
        let st = gradle_install_status(&target_dir, &gradle_user_home)?;
        let mut next = Vec::new();
        if st.installed {
            if !st.artifacts_current || st.init_script_current == Some(false) {
                next.push(format!(
                    "rewind install-gradle --always-on --profile-tier {}{dir_flag}{guh_flag}",
                    st.profile_tier.as_deref().unwrap_or("tier0")
                ));
            }
            next.push(repro_cmd);
            next.push(uninstall_cmd);
        } else {
            if !st.artifacts_current {
                next.push(format!("rewind install-gradle{dir_flag}"));
            }
            next.push(always_on_cmd);
        }
        let mut lines = vec![format!(
            "install-gradle: installed={} tier={} init_script_current={} artifacts={}",
            st.installed,
            st.profile_tier.as_deref().unwrap_or("none"),
            st.init_script_current.map_or("n/a".to_string(), |c| c.to_string()),
            gradle_artifacts_label(&st)
        )];
        lines.extend(format_gradle_status_detail_lines(&st));
        return Ok(InstallGradleOutcome { json: serde_json::to_value(&st)?, lines, next });
    }

    let was_installed = gradle_install_status(&target_dir, &gradle_user_home)?.installed;
    let mut modified: Vec<PathBuf> = Vec::new();
    let (action, next) = match op {
        GradleInstallOp::Uninstall => {
            let removed = uninstall_always_on_gradle_init(&gradle_user_home)?;
            let action = if removed.is_some() { "uninstalled" } else { "noop" };
            modified.extend(removed);
            (action, vec![status_cmd])
        }
        GradleInstallOp::AlwaysOn => {
            modified.extend(install_gradle_to_dir(&target_dir)?);
            modified.push(install_always_on_gradle_init(
                &target_dir,
                &gradle_user_home,
                args.profile_tier,
            )?);
            let action = if was_installed { "updated" } else { "installed" };
            (action, vec![status_cmd, repro_cmd, uninstall_cmd])
        }
        GradleInstallOp::Extract | GradleInstallOp::Status => {
            modified.extend(install_gradle_to_dir(&target_dir)?);
            (
                "extracted",
                vec![status_cmd, always_on_cmd, "rewind diagnose --dir .".to_string()],
            )
        }
    };

    let st = gradle_install_status(&target_dir, &gradle_user_home)?;
    let mut lines = vec![format!(
        "install-gradle: action={action} installed={} tier={} modified_files={}",
        st.installed,
        st.profile_tier.as_deref().unwrap_or("none"),
        modified.len()
    )];
    lines.extend(format_gradle_status_detail_lines(&st));
    for p in &modified {
        lines.push(format!("  modified: {}", p.display()));
    }
    if op != GradleInstallOp::Uninstall {
        let init_kts = target_dir.join("gradle/rewind-init.gradle.kts");
        let diag_kts = target_dir.join("gradle/rewind-diagnose-init.gradle.kts");
        lines.push(format!(
            "  use: ./gradlew -I {} build --rerun-tasks -Prewind.taskOrderSeed=42",
            init_kts.display()
        ));
        lines.push(format!(
            "  use: ./gradlew -I {} rewindCheck -Prewind.test=com.example.MyTest#myTest -Prewind.seeds=200",
            init_kts.display()
        ));
        lines.push(format!(
            "  use: ./gradlew -I {} test   # zero-overhead failure-report.json capture",
            diag_kts.display()
        ));
    }
    if op == GradleInstallOp::AlwaysOn {
        lines.push(
            "  disable per build: -Prewind.profile=off or REWIND_PROFILE=off".to_string(),
        );
    }
    let json = serde_json::json!({
        "action": action,
        "status": serde_json::to_value(&st)?,
        "modifiedFiles": modified,
    });
    Ok(InstallGradleOutcome { json, lines, next })
}

pub fn handle_install_gradle(args: &InstallGradleArgs) -> Result<i32> {
    let outcome = run_install_gradle(args)?;
    if args.json {
        let payload = crate::pointers::attach_next_json(outcome.json, outcome.next);
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        for line in &outcome.lines {
            println!("{line}");
        }
        for cmd in &outcome.next {
            println!("next: {cmd}");
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn check_build_materializes_init_assets_content_addressed_and_reuses_them() {
        let root = tempdir().unwrap();
        let cache = root.path().join("cache");
        let script =
            materialize_gradle_init_assets(&cache, b"// init", b"PK-plugin", b"PK-agent")
                .unwrap()
                .unwrap();
        assert!(script.ends_with("gradle/rewind-init.gradle.kts"));
        let base = script.parent().unwrap().parent().unwrap();
        assert_eq!(fs::read(base.join("lib/rewind-gradle-plugin.jar")).unwrap(), b"PK-plugin");
        assert_eq!(fs::read(base.join("lib/rewind-agent-all.jar")).unwrap(), b"PK-agent");
        // The init script finds its plugin jar at ../lib/rewind-gradle-plugin.jar.
        assert!(script.parent().unwrap().join("../lib/rewind-gradle-plugin.jar").is_file());
        let again =
            materialize_gradle_init_assets(&cache, b"// init", b"PK-plugin", b"PK-agent")
                .unwrap()
                .unwrap();
        assert_eq!(script, again);
        let other = materialize_gradle_init_assets(&cache, b"// init", b"PK-plugin-2", b"")
            .unwrap()
            .unwrap();
        assert_ne!(script, other);
        assert!(materialize_gradle_init_assets(&cache, b"// init", b"", b"")
            .unwrap()
            .is_none());
        // No leftover temporary directories.
        assert!(fs::read_dir(&cache)
            .unwrap()
            .all(|e| !e.unwrap().file_name().to_string_lossy().ends_with(".tmp")));
    }

    #[test]
    fn non_tty_and_agent_env_vars_are_refused() {
        let err = check_human_interactive_with(false, |_| None).unwrap_err();
        assert!(err.to_string().contains(NON_TTY_REFUSAL_MSG));

        for var in BLOCKED_ENV_VARS {
            let err = check_human_interactive_with(true, |k| {
                if k == *var {
                    Some("1".to_string())
                } else {
                    None
                }
            })
            .unwrap_err();
            assert!(
                err.to_string().contains(NON_TTY_REFUSAL_MSG),
                "expected refusal for {var}: {err}"
            );
        }

        assert!(check_human_interactive_with(true, |_| None).is_ok());
        assert!(check_human_interactive_with(true, |_| Some("   ".to_string())).is_ok());
    }

    #[test]
    fn install_overwrites_cleanly_and_uninstall_removes_only_rewind_plugins() {
        let dir = tempdir().unwrap();
        let home = dir.path();

        // Create sibling plugins that MUST remain untouched across install & uninstall.
        let sibling_antigravity = home.join(".gemini/config/plugins/other-plugin/plugin.json");
        let sibling_copilot = home.join(".copilot/installed-plugins/other-plugin/plugin.json");
        let sibling_claude = home.join(".claude/plugins/other-plugin/plugin.json");
        for p in [&sibling_antigravity, &sibling_copilot, &sibling_claude] {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, "keep-me").unwrap();
        }

        // A pre-manifest install: a stale Rewind file is replaced, a user's own file is kept.
        let stale_file = home.join(".claude/plugins/rewind/skills/rewind-debug/SKILL.md");
        fs::create_dir_all(stale_file.parent().unwrap()).unwrap();
        fs::write(&stale_file, "stale").unwrap();
        let user_file = home.join(".claude/plugins/rewind/notes.txt");
        fs::write(&user_file, "mine").unwrap();

        let sel = SkillSelection {
            include_debug: true,
            include_gradle_skill: true,
            include_repro: true,
            include_boundary: true,
            include_gradle_bundle: false,
        };
        install_plugins_to_home(SkillTarget::All, home, sel).unwrap();

        assert_eq!(fs::read_to_string(&stale_file).unwrap(), SKILL_REWIND_DEBUG);
        assert_eq!(fs::read_to_string(&user_file).unwrap(), "mine");
        assert!(home.join(".claude/plugins/rewind").join(PLUGIN_MANIFEST_NAME).is_file());

        // Antigravity bundle
        assert_eq!(
            fs::read_to_string(home.join(".gemini/config/plugins/rewind/plugin.json")).unwrap(),
            ANTIGRAVITY_PLUGIN_JSON
        );
        assert_eq!(
            fs::read_to_string(home.join(".gemini/config/plugins/rewind/mcp_config.json")).unwrap(),
            ANTIGRAVITY_MCP_CONFIG
        );
        assert_eq!(
            fs::read_to_string(home.join(".gemini/config/plugins/rewind/rules/AGENTS.md")).unwrap(),
            ANTIGRAVITY_RULES_MD
        );
        assert_eq!(
            fs::read_to_string(
                home.join(".gemini/config/plugins/rewind/skills/rewind-debug/SKILL.md")
            )
            .unwrap(),
            SKILL_REWIND_DEBUG
        );
        assert_eq!(
            fs::read_to_string(
                home.join(".gemini/config/plugins/rewind/skills/rewind-gradle-build/SKILL.md")
            )
            .unwrap(),
            SKILL_REWIND_GRADLE_BUILD
        );
        assert_eq!(
            fs::read_to_string(
                home.join(".gemini/config/plugins/rewind/skills/rewind-repro/SKILL.md")
            )
            .unwrap(),
            SKILL_REWIND_REPRO
        );
        assert_eq!(
            fs::read_to_string(
                home.join(".gemini/config/plugins/rewind/skills/rewind-boundary/SKILL.md")
            )
            .unwrap(),
            SKILL_REWIND_BOUNDARY
        );

        // Copilot bundle
        assert_eq!(
            fs::read_to_string(home.join(".copilot/installed-plugins/rewind/plugin.json")).unwrap(),
            COPILOT_PLUGIN_JSON
        );
        assert_eq!(
            fs::read_to_string(home.join(".copilot/installed-plugins/rewind/mcp.json")).unwrap(),
            COPILOT_MCP_JSON
        );
        assert_eq!(
            fs::read_to_string(
                home.join(".copilot/installed-plugins/rewind/com.github.copilot/agents/rewind.agent.md")
            )
            .unwrap(),
            COPILOT_AGENT_MD
        );
        assert_eq!(
            fs::read_to_string(
                home.join(".copilot/installed-plugins/rewind/skills/rewind-debug/SKILL.md")
            )
            .unwrap(),
            SKILL_REWIND_DEBUG
        );
        assert_eq!(
            fs::read_to_string(
                home.join(".copilot/installed-plugins/rewind/skills/rewind-gradle-build/SKILL.md")
            )
            .unwrap(),
            SKILL_REWIND_GRADLE_BUILD
        );
        assert_eq!(
            fs::read_to_string(
                home.join(".copilot/installed-plugins/rewind/skills/rewind-repro/SKILL.md")
            )
            .unwrap(),
            SKILL_REWIND_REPRO
        );
        assert_eq!(
            fs::read_to_string(
                home.join(".copilot/installed-plugins/rewind/skills/rewind-boundary/SKILL.md")
            )
            .unwrap(),
            SKILL_REWIND_BOUNDARY
        );

        // Claude bundle
        assert_eq!(
            fs::read_to_string(home.join(".claude/plugins/rewind/.claude-plugin/plugin.json"))
                .unwrap(),
            CLAUDE_PLUGIN_JSON
        );
        assert_eq!(
            fs::read_to_string(home.join(".claude/plugins/rewind/.mcp.json")).unwrap(),
            CLAUDE_MCP_JSON
        );
        assert_eq!(
            fs::read_to_string(home.join(".claude/plugins/rewind/CLAUDE.md")).unwrap(),
            CLAUDE_MD
        );
        assert_eq!(
            fs::read_to_string(home.join(".claude/plugins/rewind/skills/rewind-debug/SKILL.md"))
                .unwrap(),
            SKILL_REWIND_DEBUG
        );
        assert_eq!(
            fs::read_to_string(
                home.join(".claude/plugins/rewind/skills/rewind-gradle-build/SKILL.md")
            )
            .unwrap(),
            SKILL_REWIND_GRADLE_BUILD
        );
        assert_eq!(
            fs::read_to_string(home.join(".claude/plugins/rewind/skills/rewind-repro/SKILL.md"))
                .unwrap(),
            SKILL_REWIND_REPRO
        );
        assert_eq!(
            fs::read_to_string(
                home.join(".claude/plugins/rewind/skills/rewind-boundary/SKILL.md")
            )
            .unwrap(),
            SKILL_REWIND_BOUNDARY
        );

        // Test --without-gradle selection removes rewind-gradle-build while retaining other skills
        let no_gradle = SkillSelection::from_args(&InstallSkillsArgs {
            target: SkillTarget::Claude,
            without_gradle: true,
            with_gradle: false,
            only: None,
        });
        install_plugins_to_home(SkillTarget::Claude, home, no_gradle).unwrap();
        assert!(home
            .join(".claude/plugins/rewind/skills/rewind-debug/SKILL.md")
            .is_file());
        assert!(home
            .join(".claude/plugins/rewind/skills/rewind-repro/SKILL.md")
            .is_file());
        assert!(home
            .join(".claude/plugins/rewind/skills/rewind-boundary/SKILL.md")
            .is_file());
        assert!(!home
            .join(".claude/plugins/rewind/skills/rewind-gradle-build/SKILL.md")
            .exists());

        // Test --only repro and --only boundary
        let only_repro = SkillSelection::from_args(&InstallSkillsArgs {
            target: SkillTarget::Claude,
            without_gradle: false,
            with_gradle: false,
            only: Some(SkillFilter::Repro),
        });
        assert!(!only_repro.include_debug);
        assert!(!only_repro.include_gradle_skill);
        assert!(only_repro.include_repro);
        assert!(!only_repro.include_boundary);
        install_plugins_to_home(SkillTarget::Claude, home, only_repro).unwrap();
        assert!(home
            .join(".claude/plugins/rewind/skills/rewind-repro/SKILL.md")
            .is_file());
        assert!(!home
            .join(".claude/plugins/rewind/skills/rewind-debug/SKILL.md")
            .exists());

        let only_boundary = SkillSelection::from_args(&InstallSkillsArgs {
            target: SkillTarget::Claude,
            without_gradle: false,
            with_gradle: false,
            only: Some(SkillFilter::Boundary),
        });
        assert!(!only_boundary.include_debug);
        assert!(!only_boundary.include_gradle_skill);
        assert!(!only_boundary.include_repro);
        assert!(only_boundary.include_boundary);
        install_plugins_to_home(SkillTarget::Claude, home, only_boundary).unwrap();
        assert!(home
            .join(".claude/plugins/rewind/skills/rewind-boundary/SKILL.md")
            .is_file());
        assert!(!home
            .join(".claude/plugins/rewind/skills/rewind-repro/SKILL.md")
            .exists());

        // Uninstall removes ONLY Rewind's files: the user's file (and its directory) survives
        // every reinstall and the uninstall; sibling plugins are untouched.
        assert_eq!(fs::read_to_string(&user_file).unwrap(), "mine");
        let outcomes = uninstall_plugins_from_home(SkillTarget::All, home).unwrap();
        assert_eq!(outcomes.len(), 3);
        assert!(!home.join(".gemini/config/plugins/rewind").exists());
        assert!(!home.join(".copilot/installed-plugins/rewind").exists());
        let claude = outcomes.iter().find(|o| o.root.ends_with(".claude/plugins/rewind")).unwrap();
        assert!(!claude.root_removed);
        assert_eq!(claude.kept, vec![user_file.clone()]);
        assert_eq!(fs::read_to_string(&user_file).unwrap(), "mine");
        assert!(!home.join(".claude/plugins/rewind/skills").exists());
        assert!(!home.join(".claude/plugins/rewind/CLAUDE.md").exists());

        for p in [&sibling_antigravity, &sibling_copilot, &sibling_claude] {
            assert_eq!(fs::read_to_string(p).unwrap(), "keep-me");
        }
    }

    fn full_selection() -> SkillSelection {
        SkillSelection {
            include_debug: true,
            include_gradle_skill: true,
            include_repro: true,
            include_boundary: true,
            include_gradle_bundle: false,
        }
    }

    /// Every file under `dir` with its contents, for before/after comparison.
    fn snapshot_tree(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut files: Vec<(PathBuf, Vec<u8>)> = list_files_rel(dir)
            .unwrap()
            .into_iter()
            .map(|rel| {
                let bytes = fs::read(dir.join(&rel)).unwrap();
                (rel, bytes)
            })
            .collect();
        files.sort();
        files
    }

    #[test]
    fn install_skills_failure_mid_install_leaves_previous_install_intact() {
        let tmp = tempdir().unwrap();
        let home = tmp.path();
        let only_repro = SkillSelection {
            include_debug: false,
            include_gradle_skill: false,
            include_repro: true,
            include_boundary: false,
            include_gradle_bundle: false,
        };
        install_plugins_to_home(SkillTarget::All, home, only_repro).unwrap();
        fs::write(home.join(".claude/plugins/rewind/notes.txt"), "mine").unwrap();
        let parents = [
            home.join(".gemini/config/plugins"),
            home.join(".copilot/installed-plugins"),
            home.join(".claude/plugins"),
        ];
        let before: Vec<_> = parents.iter().map(|p| snapshot_tree(p)).collect();

        // Failure while staging the second root: nothing live was touched.
        let mut writes = 0;
        let err = install_plugins_to_home_with(SkillTarget::All, home, full_selection(), &mut |step: PluginInstallStep, path: &Path| -> Result<()> {
            if step == PluginInstallStep::StageFile && path.to_string_lossy().contains(".copilot") {
                writes += 1;
                if writes == 2 {
                    bail!("simulated disk full");
                }
            }
            Ok(())
        })
        .unwrap_err();
        assert!(format!("{err:#}").contains("simulated disk full"));
        let after: Vec<_> = parents.iter().map(|p| snapshot_tree(p)).collect();
        assert_eq!(before, after, "staging failure must not change any install");

        // Failure swapping the last root after two roots were already swapped: all rolled back.
        let claude_root = home.join(".claude/plugins/rewind");
        let err = install_plugins_to_home_with(SkillTarget::All, home, full_selection(), &mut |step: PluginInstallStep, path: &Path| -> Result<()> {
            if step == PluginInstallStep::Swap && path == claude_root.as_path() {
                bail!("simulated rename failure");
            }
            Ok(())
        })
        .unwrap_err();
        assert!(format!("{err:#}").contains("rolled back"));
        let after: Vec<_> = parents.iter().map(|p| snapshot_tree(p)).collect();
        assert_eq!(before, after, "swap failure must restore every previous install");
        assert!(!home.join(".gemini/config/plugins/rewind/skills/rewind-debug").exists());

        // And a successful reinstall still works afterwards, keeping the user's file.
        install_plugins_to_home(SkillTarget::All, home, full_selection()).unwrap();
        assert!(home.join(".gemini/config/plugins/rewind/skills/rewind-debug/SKILL.md").is_file());
        assert_eq!(fs::read_to_string(claude_root.join("notes.txt")).unwrap(), "mine");
        for parent in &parents {
            for entry in fs::read_dir(parent).unwrap() {
                let name = entry.unwrap().file_name().to_string_lossy().into_owned();
                assert_eq!(name, "rewind", "leftover staging/old dir {name} in {}", parent.display());
            }
        }
    }

    #[test]
    fn uninstall_skills_keeps_unmanaged_files_including_for_pre_manifest_installs() {
        let tmp = tempdir().unwrap();
        let home = tmp.path();
        install_plugins_to_home(SkillTarget::All, home, full_selection()).unwrap();
        let claude_root = home.join(".claude/plugins/rewind");
        let own_skill = claude_root.join("skills/my-own/SKILL.md");
        fs::create_dir_all(own_skill.parent().unwrap()).unwrap();
        fs::write(&own_skill, "user skill").unwrap();
        // Simulate an install that predates the manifest: fall back to the embedded file list.
        let ag_root = home.join(".gemini/config/plugins/rewind");
        fs::remove_file(ag_root.join(PLUGIN_MANIFEST_NAME)).unwrap();
        let ag_user = ag_root.join("rules/LOCAL.md");
        fs::write(&ag_user, "local rule").unwrap();

        let outcomes = uninstall_plugins_from_home(SkillTarget::All, home).unwrap();
        let by_root = |r: &Path| outcomes.iter().find(|o| o.root == r).unwrap().clone();
        let claude = by_root(&claude_root);
        assert!(!claude.root_removed);
        assert_eq!(claude.kept, vec![own_skill.clone()]);
        assert_eq!(fs::read_to_string(&own_skill).unwrap(), "user skill");
        assert!(!claude_root.join("skills/rewind-debug").exists(), "emptied dirs are removed");
        assert!(!claude_root.join(PLUGIN_MANIFEST_NAME).exists());
        let ag = by_root(&ag_root);
        assert!(!ag.root_removed);
        assert_eq!(ag.kept, vec![ag_user.clone()]);
        assert!(!ag_root.join("rules/AGENTS.md").exists());
        assert!(!ag_root.join("plugin.json").exists());
        let copilot = by_root(&home.join(".copilot/installed-plugins/rewind"));
        assert!(copilot.root_removed && copilot.kept.is_empty());
        // Second uninstall is a no-op on what is left.
        let again = uninstall_plugins_from_home(SkillTarget::All, home).unwrap();
        assert!(again.iter().all(|o| o.removed.is_empty()));
        assert_eq!(fs::read_to_string(&own_skill).unwrap(), "user skill");
    }

    #[test]
    fn install_gradle_writes_init_scripts_and_jars_when_available() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("rewind-home");
        // Only run full JAR assertion when JARs are embedded or present in repo build dirs.
        if !EMBEDDED_AGENT_JAR.is_empty()
            && !EMBEDDED_GRADLE_PLUGIN_JAR.is_empty()
            && !EMBEDDED_DIAGNOSE_PLUGIN_JAR.is_empty()
        {
            install_gradle_to_dir(&target).unwrap();
            assert_eq!(
                fs::read_to_string(target.join("gradle/rewind-init.gradle.kts")).unwrap(),
                GRADLE_INIT_KTS
            );
            assert_eq!(
                fs::read_to_string(target.join("gradle/rewind-diagnose-init.gradle.kts"))
                    .unwrap(),
                GRADLE_DIAGNOSE_INIT_KTS
            );
            assert_eq!(
                fs::read_to_string(target.join("gradle/rewind-profile-init.gradle.kts"))
                    .unwrap(),
                GRADLE_PROFILE_INIT_KTS
            );
            assert!(target.join("lib/rewind-agent-all.jar").is_file());
            assert!(target.join("lib/rewind-gradle-plugin.jar").is_file());
            assert!(target.join("lib/rewind-diagnose-plugin.jar").is_file());
        }
    }

    #[test]
    fn install_gradle_always_on_installs_and_uninstalls_cleanly() {
        let dir = tempdir().unwrap();
        let custom_plugin_dir = dir.path().join("custom-rewind");
        let gradle_user_home = dir.path().join("gradle-home");
        let init_d = gradle_user_home.join("init.d");
        fs::create_dir_all(&init_d).unwrap();

        // Sibling init.d script MUST remain untouched across install & uninstall.
        let sibling_script = init_d.join("custom.gradle.kts");
        fs::write(&sibling_script, "// user custom init\n").unwrap();

        // Tier 0 with custom --dir embeds rewind.pluginJar fallback without profileTier override.
        let tier0_dest =
            install_always_on_gradle_init(&custom_plugin_dir, &gradle_user_home, ProfileTier::Tier0)
                .unwrap();
        assert_eq!(tier0_dest, init_d.join("rewind-profile-init.gradle.kts"));
        let tier0_script = fs::read_to_string(&tier0_dest).unwrap();
        assert!(tier0_script.contains("RewindProfilePlugin"));
        assert!(tier0_script.contains("rewind-gradle-plugin.jar"));
        assert!(tier0_script.contains("System.setProperty(\"rewind.pluginJar\""));
        assert!(!tier0_script.contains("System.setProperty(\"rewind.profileTier\""));

        // Tier 1 injects default rewind.profileTier = "tier1" fallback inside runCatching.
        let tier1_dest =
            install_always_on_gradle_init(&custom_plugin_dir, &gradle_user_home, ProfileTier::Tier1)
                .unwrap();
        let tier1_script = fs::read_to_string(&tier1_dest).unwrap();
        assert!(tier1_script.contains("System.setProperty(\"rewind.profileTier\", \"tier1\")"));
        assert!(tier1_script.contains("System.setProperty(\"rewind.pluginJar\""));

        // Uninstall removes only rewind-profile-init.gradle.kts and leaves sibling intact.
        let removed = uninstall_always_on_gradle_init(&gradle_user_home).unwrap();
        assert_eq!(removed, Some(tier1_dest.clone()));
        assert!(!tier1_dest.exists());
        assert_eq!(fs::read_to_string(&sibling_script).unwrap(), "// user custom init\n");

        // Second uninstall is a clean no-op returning Ok(None).
        assert_eq!(uninstall_always_on_gradle_init(&gradle_user_home).unwrap(), None);

        // Handler with --uninstall alone returns 0 without reinstalling plugin dir.
        let non_reinstalled_dir = dir.path().join("should-not-exist");
        let code = handle_install_gradle(&InstallGradleArgs {
            dir: Some(non_reinstalled_dir.clone()),
            always_on: false,
            profile_tier: ProfileTier::Tier0,
            uninstall: true,
            status: false,
            gradle_user_home: Some(gradle_user_home.clone()),
            json: false,
        })
        .unwrap();
        assert_eq!(code, 0);
        assert!(!non_reinstalled_dir.exists());
        assert_eq!(fs::read_to_string(&sibling_script).unwrap(), "// user custom init\n");
    }

    #[test]
    fn install_gradle_cli_rejects_conflicting_operations_with_usage_error() {
        use clap::Parser;
        #[derive(Parser, Debug)]
        struct Cli {
            #[command(flatten)]
            args: InstallGradleArgs,
        }
        for bad in [
            &["x", "--uninstall", "--always-on"][..],
            &["x", "--status", "--always-on"],
            &["x", "--status", "--uninstall"],
            &["x", "--status", "--profile-tier", "tier1"],
            &["x", "--uninstall", "--profile-tier", "tier2"],
        ] {
            let err = Cli::try_parse_from(bad).unwrap_err();
            assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict, "{bad:?}");
            assert_eq!(err.exit_code(), 2);
            assert!(err.to_string().contains("cannot be used with"), "{err}");
        }
        for ok in [
            &["x"][..],
            &["x", "--status", "--json", "--dir", "d", "--gradle-user-home", "g"],
            &["x", "--always-on", "--profile-tier", "tier1", "--json"],
            &["x", "--uninstall", "--json"],
        ] {
            Cli::try_parse_from(ok).unwrap_or_else(|e| panic!("{ok:?}: {e}"));
        }
    }

    fn gradle_args(dir: &Path, guh: &Path) -> InstallGradleArgs {
        InstallGradleArgs {
            dir: Some(dir.to_path_buf()),
            always_on: false,
            profile_tier: ProfileTier::Tier0,
            uninstall: false,
            status: false,
            gradle_user_home: Some(guh.to_path_buf()),
            json: false,
        }
    }

    #[test]
    fn install_gradle_status_reports_not_installed_installed_and_stale() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("rewind");
        let guh = tmp.path().join("gradle home");

        // Not installed: nothing written by --status.
        let st = gradle_install_status(&dir, &guh).unwrap();
        assert!(!st.installed);
        assert_eq!(st.profile_tier, None);
        assert_eq!(st.init_script_current, None);
        assert!(!st.artifacts_installed && !st.artifacts_current);
        let out = run_install_gradle(&InstallGradleArgs { status: true, ..gradle_args(&dir, &guh) })
            .unwrap();
        assert!(!dir.exists() && !guh.exists(), "--status must not write");
        assert!(out.lines[0].starts_with("install-gradle: installed=false tier=none"));
        assert!(out.next.iter().any(|n| n.contains("install-gradle --always-on --dir ")
            && n.contains("--gradle-user-home '")));

        // Installed at tier1 (init script rendered against `dir`).
        let init = install_always_on_gradle_init(&dir, &guh, ProfileTier::Tier1).unwrap();
        let st = gradle_install_status(&dir, &guh).unwrap();
        assert!(st.installed);
        assert_eq!(st.init_script_path, init);
        assert_eq!(st.profile_tier.as_deref(), Some("tier1"));
        assert_eq!(st.plugin_jar, Some(dir.join("lib").join("rewind-gradle-plugin.jar")));
        assert_eq!(st.init_script_current, Some(true));
        let st0 = {
            install_always_on_gradle_init(&dir, &guh, ProfileTier::Tier0).unwrap();
            gradle_install_status(&dir, &guh).unwrap()
        };
        assert_eq!(st0.profile_tier.as_deref(), Some("tier0"));
        assert_eq!(st0.init_script_current, Some(true));

        // Stale init script (edited / older binary) is reported, not hidden.
        fs::write(&init, "// old rewind init script\n").unwrap();
        let st = gradle_install_status(&dir, &guh).unwrap();
        assert!(st.installed);
        assert_eq!(st.init_script_current, Some(false));

        // Artifact states: current, stale, missing, unverified.
        let adir = tmp.path().join("artifacts");
        fs::create_dir_all(adir.join("gradle")).unwrap();
        fs::write(adir.join("gradle/a.kts"), "A").unwrap();
        fs::write(adir.join("gradle/b.kts"), "old").unwrap();
        fs::write(adir.join("gradle/d.jar"), "x").unwrap();
        let expected: Vec<(PathBuf, Option<&[u8]>)> = vec![
            (PathBuf::from("gradle/a.kts"), Some(&b"A"[..])),
            (PathBuf::from("gradle/b.kts"), Some(&b"new"[..])),
            (PathBuf::from("gradle/c.kts"), Some(&b"C"[..])),
            (PathBuf::from("gradle/d.jar"), None),
        ];
        let states: Vec<&str> =
            gradle_artifact_states(&adir, &expected).iter().map(|s| s.state).collect();
        assert_eq!(states, ["current", "stale", "missing", "unverified"]);

        // Extracted scripts that drift from the embedded copies are stale.
        fs::create_dir_all(dir.join("gradle")).unwrap();
        fs::write(dir.join("gradle/rewind-init.gradle.kts"), "// drifted\n").unwrap();
        let st = gradle_install_status(&dir, &guh).unwrap();
        let init_state = st
            .artifacts
            .iter()
            .find(|a| a.path.ends_with("gradle/rewind-init.gradle.kts"))
            .unwrap();
        assert_eq!(init_state.state, "stale");
        assert!(!st.artifacts_current);
    }

    #[test]
    fn install_gradle_json_shape_and_next_pointers_per_operation() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("rewind");
        let guh = tmp.path().join("g");

        let st = run_install_gradle(&InstallGradleArgs { status: true, json: true, ..gradle_args(&dir, &guh) })
            .unwrap();
        for key in [
            "installed",
            "initScriptPath",
            "profileTier",
            "pluginJar",
            "initScriptCurrent",
            "gradleUserHome",
            "dir",
            "artifactsInstalled",
            "artifactsCurrent",
            "artifacts",
        ] {
            assert!(st.json.get(key).is_some(), "status json missing {key}: {}", st.json);
        }
        let payload = crate::pointers::attach_next_json(st.json.clone(), st.next.clone());
        assert!(payload["next"].as_array().is_some_and(|n| !n.is_empty()));

        let un = run_install_gradle(&InstallGradleArgs { uninstall: true, json: true, ..gradle_args(&dir, &guh) })
            .unwrap();
        assert_eq!(un.json["action"], "noop");
        assert!(un.json["modifiedFiles"].as_array().is_some_and(|m| m.is_empty()));
        assert_eq!(un.json["status"]["installed"], false);
        // After --uninstall the only pointer is --status, keeping the redirect flags.
        assert_eq!(un.next.len(), 1);
        assert!(un.next[0].starts_with("rewind install-gradle --status --dir "));
        assert!(un.next[0].contains(" --gradle-user-home "));

        // Mutually exclusive operations are rejected instead of silently picking one.
        let err = run_install_gradle(&InstallGradleArgs {
            uninstall: true,
            always_on: true,
            ..gradle_args(&dir, &guh)
        })
        .unwrap_err();
        assert!(err.to_string().contains("mutually exclusive"));
        assert!(!guh.join("init.d").exists());

        // Install/always-on only when the jars are available to this test binary.
        if !EMBEDDED_GRADLE_PLUGIN_JAR.is_empty()
            && !EMBEDDED_AGENT_JAR.is_empty()
            && !EMBEDDED_DIAGNOSE_PLUGIN_JAR.is_empty()
        {
            let on = run_install_gradle(&InstallGradleArgs {
                always_on: true,
                profile_tier: ProfileTier::Tier2,
                json: true,
                ..gradle_args(&dir, &guh)
            })
            .unwrap();
            assert_eq!(on.json["action"], "installed");
            assert_eq!(on.json["status"]["installed"], true);
            assert_eq!(on.json["status"]["profileTier"], "tier2");
            assert_eq!(on.json["status"]["artifactsCurrent"], true);
            assert_eq!(on.json["modifiedFiles"].as_array().unwrap().len(), 7);
            assert!(on.next.iter().any(|n| n.starts_with("rewind install-gradle --uninstall --gradle-user-home ")));
            let un = run_install_gradle(&InstallGradleArgs { uninstall: true, ..gradle_args(&dir, &guh) })
                .unwrap();
            assert!(un.lines[0].starts_with("install-gradle: action=uninstalled installed=false"));
            assert!(dir.join("lib/rewind-gradle-plugin.jar").is_file(), "uninstall keeps artifacts");
        }
    }
}
