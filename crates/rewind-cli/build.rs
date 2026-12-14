use std::env;
use std::fs;
use std::path::{Path, PathBuf};

struct EmbeddedJarSpec {
    env_var: &'static str,
    const_name: &'static str,
    embedded_rel: &'static str,
    workspace_rel: &'static str,
    out_filename: &'static str,
}

const JARS: &[EmbeddedJarSpec] = &[
    EmbeddedJarSpec {
        env_var: "REWIND_EMBED_AGENT_JAR",
        const_name: "EMBEDDED_AGENT_JAR",
        embedded_rel: "embedded/rewind-agent-all.jar",
        workspace_rel: "../../java/rewind-agent/build/libs/rewind-agent-all.jar",
        out_filename: "rewind-agent-all.jar",
    },
    EmbeddedJarSpec {
        env_var: "REWIND_EMBED_GRADLE_PLUGIN_JAR",
        const_name: "EMBEDDED_GRADLE_PLUGIN_JAR",
        embedded_rel: "embedded/rewind-gradle-plugin-0.1.0.jar",
        workspace_rel: "../../java/rewind-gradle-plugin/build/libs/rewind-gradle-plugin-0.1.0.jar",
        out_filename: "rewind-gradle-plugin.jar",
    },
    EmbeddedJarSpec {
        env_var: "REWIND_EMBED_DIAGNOSE_PLUGIN_JAR",
        const_name: "EMBEDDED_DIAGNOSE_PLUGIN_JAR",
        embedded_rel: "embedded/rewind-diagnose-plugin-0.1.0.jar",
        workspace_rel: "../../java/rewind-diagnose-plugin/build/libs/rewind-diagnose-plugin-0.1.0.jar",
        out_filename: "rewind-diagnose-plugin.jar",
    },
];

fn resolve_jar(manifest_dir: &Path, spec: &EmbeddedJarSpec) -> Option<PathBuf> {
    if let Ok(env_path) = env::var(spec.env_var) {
        let trimmed = env_path.trim();
        if !trimmed.is_empty() {
            let direct = PathBuf::from(trimmed);
            if direct.is_file() {
                return Some(direct);
            }
            let relative = manifest_dir.join(trimmed);
            if relative.is_file() {
                return Some(relative);
            }
        }
    }

    let embedded = manifest_dir.join(spec.embedded_rel);
    if embedded.is_file() {
        return Some(embedded);
    }

    let workspace = manifest_dir.join(spec.workspace_rel);
    if workspace.is_file() {
        return Some(workspace);
    }

    None
}

fn skip_jvm_embed() -> bool {
    env::var("REWIND_SKIP_JVM_EMBED")
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
}

fn main() {
    println!("cargo:rerun-if-env-changed=REWIND_SKIP_JVM_EMBED");
    let skip_embed = skip_jvm_embed();
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let mut generated = String::new();

    for spec in JARS {
        println!("cargo:rerun-if-env-changed={}", spec.env_var);
        println!("cargo:rerun-if-changed={}", spec.embedded_rel);
        println!("cargo:rerun-if-changed={}", spec.workspace_rel);

        let out_jar = out_dir.join(spec.out_filename);
        if !skip_embed {
            if let Some(jar_path) = resolve_jar(&manifest_dir, spec) {
                fs::copy(&jar_path, &out_jar).unwrap_or_else(|err| {
                    panic!(
                        "failed to copy embedded jar from {} to {}: {err}",
                        jar_path.display(),
                        out_jar.display()
                    )
                });
                generated.push_str(&format!(
                    "pub const {}: &[u8] = include_bytes!(concat!(env!(\"OUT_DIR\"), \"/{}\"));\n",
                    spec.const_name, spec.out_filename
                ));
                continue;
            }
        }
        let _ = fs::remove_file(&out_jar);
        generated.push_str(&format!("pub const {}: &[u8] = &[];\n", spec.const_name));
    }

    let out_rs = out_dir.join("embedded_gradle_jars.rs");
    fs::write(&out_rs, generated).expect("failed to write embedded_gradle_jars.rs");
}
