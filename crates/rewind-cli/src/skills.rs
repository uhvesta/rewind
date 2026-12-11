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

    /// Install the always-on Gradle profiler init script into `<GRADLE_USER_HOME>/init.d/`.
    #[arg(long)]
    pub always_on: bool,

    /// Default profiling tier embedded into the always-on init script (`tier0`, `tier1`, or `tier2`).
    #[arg(long, value_enum, default_value_t = ProfileTier::Tier0)]
    pub profile_tier: ProfileTier,

    /// Remove the always-on Gradle profiler init script from `<GRADLE_USER_HOME>/init.d/`.
    #[arg(long)]
    pub uninstall: bool,

    /// Override Gradle user home directory (defaults to `$GRADLE_USER_HOME` or `~/.gradle`).
    #[arg(long, value_name = "PATH")]
    pub gradle_user_home: Option<PathBuf>,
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

/// Overwrites only the targeted `rewind` plugin directories cleanly (removing any stale files
/// inside `rewind/` first, while never touching sibling plugins).
pub fn install_plugins_to_home(
    target: SkillTarget,
    home_dir: &Path,
    selection: SkillSelection,
) -> Result<Vec<PathBuf>> {
    let roots = target_plugin_roots(target, home_dir);
    for (_, root) in &roots {
        if root.exists() {
            fs::remove_dir_all(root).with_context(|| {
                format!("failed to clean existing plugin directory {}", root.display())
            })?;
        }
    }

    let files = planned_plugin_files(target, home_dir, selection);
    let mut written = Vec::with_capacity(files.len());
    for (path, content) in files {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create directory {}", parent.display()))?;
        }
        fs::write(&path, content)
            .with_context(|| format!("failed to write {}", path.display()))?;
        written.push(path);
    }

    if selection.include_gradle_bundle {
        let gradle_dir = home_dir.join(".rewind");
        let gradle_written = install_gradle_to_dir(&gradle_dir)?;
        written.extend(gradle_written);
    }

    Ok(written)
}

pub fn uninstall_plugins_from_home(
    target: SkillTarget,
    home_dir: &Path,
) -> Result<Vec<PathBuf>> {
    let mut removed = Vec::new();
    for (_, root) in target_plugin_roots(target, home_dir) {
        if root.exists() {
            fs::remove_dir_all(&root).with_context(|| {
                format!("failed to remove plugin directory {}", root.display())
            })?;
            removed.push(root);
        }
    }
    Ok(removed)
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

    println!("This will cleanly overwrite the following Rewind plugin directories:");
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

    println!("This will remove ONLY the following Rewind plugin directories:");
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

    let removed = uninstall_plugins_from_home(args.target, &home_dir)?;
    for dir in &removed {
        println!("Removed {}", dir.display());
        any_removed = true;
    }
    if !any_removed {
        println!("No installed Rewind plugin directories found.");
    }
    Ok(0)
}

pub fn handle_install_gradle(args: &InstallGradleArgs) -> Result<i32> {
    if args.uninstall {
        let gradle_user_home = resolve_gradle_user_home(args.gradle_user_home.as_deref())?;
        match uninstall_always_on_gradle_init(&gradle_user_home)? {
            Some(removed) => {
                println!(
                    "Removed always-on Gradle profiler init script: {}",
                    removed.display()
                );
            }
            None => {
                println!(
                    "No always-on Gradle profiler init script found under {}",
                    gradle_user_home.join("init.d").display()
                );
            }
        }
        if !args.always_on {
            return Ok(0);
        }
    }

    let target_dir = resolve_default_gradle_dir(args.dir.as_deref())?;
    let written = install_gradle_to_dir(&target_dir)?;

    println!("Installed Rewind Gradle artifacts to {}:", target_dir.display());
    for p in &written {
        println!("  {}", p.display());
    }

    if args.always_on {
        let gradle_user_home = resolve_gradle_user_home(args.gradle_user_home.as_deref())?;
        let init_dest =
            install_always_on_gradle_init(&target_dir, &gradle_user_home, args.profile_tier)?;
        println!();
        println!(
            "Installed always-on Gradle profiler (tier={}) to:",
            args.profile_tier.as_str()
        );
        println!("  {}", init_dest.display());
        println!("Disable for any build with `-Prewind.profile=off` or `REWIND_PROFILE=off`.");
        println!(
            "Uninstall cleanly with: rewind install-gradle --uninstall{}",
            args.gradle_user_home
                .as_ref()
                .map(|p| format!(" --gradle-user-home {}", p.display()))
                .unwrap_or_default()
        );
    }

    let init_kts = target_dir.join("gradle/rewind-init.gradle.kts");
    let diag_kts = target_dir.join("gradle/rewind-diagnose-init.gradle.kts");
    println!();
    println!("Use in any Gradle project without modifying build files:");
    println!(
        "  ./gradlew -I {} build --rerun-tasks -Prewind.taskOrderSeed=42",
        init_kts.display()
    );
    println!(
        "  ./gradlew -I {} rewindCheck -Prewind.test=com.example.MyTest#myTest -Prewind.seeds=200",
        init_kts.display()
    );
    println!(
        "  ./gradlew -I {} test   # zero-overhead failure-report.json capture",
        diag_kts.display()
    );
    println!("next: rewind diagnose --dir .");
    println!("next: rewind repro --last");
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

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

        // Plant a stale file inside our plugin dirs to verify clean overwrite.
        let stale_file = home.join(".claude/plugins/rewind/stale.txt");
        fs::create_dir_all(stale_file.parent().unwrap()).unwrap();
        fs::write(&stale_file, "stale").unwrap();

        let sel = SkillSelection {
            include_debug: true,
            include_gradle_skill: true,
            include_repro: true,
            include_boundary: true,
            include_gradle_bundle: false,
        };
        install_plugins_to_home(SkillTarget::All, home, sel).unwrap();

        // Stale file was cleaned up.
        assert!(!stale_file.exists());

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

        // Uninstall removes ONLY rewind plugin directories and leaves sibling plugins intact.
        let removed = uninstall_plugins_from_home(SkillTarget::All, home).unwrap();
        assert_eq!(removed.len(), 3);
        assert!(!home.join(".gemini/config/plugins/rewind").exists());
        assert!(!home.join(".copilot/installed-plugins/rewind").exists());
        assert!(!home.join(".claude/plugins/rewind").exists());

        for p in [&sibling_antigravity, &sibling_copilot, &sibling_claude] {
            assert_eq!(fs::read_to_string(p).unwrap(), "keep-me");
        }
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
            gradle_user_home: Some(gradle_user_home.clone()),
        })
        .unwrap();
        assert_eq!(code, 0);
        assert!(!non_reinstalled_dir.exists());
        assert_eq!(fs::read_to_string(&sibling_script).unwrap(), "// user custom init\n");
    }
}
