use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn resolve_agent_jar(manifest_dir: &Path) -> Option<PathBuf> {
    if let Ok(env_path) = env::var("REWIND_EMBED_AGENT_JAR") {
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

    let workspace_jar = manifest_dir.join("../../java/rewind-agent/build/libs/rewind-agent-all.jar");
    if workspace_jar.is_file() {
        return Some(workspace_jar);
    }

    None
}

fn main() {
    println!("cargo:rerun-if-env-changed=REWIND_EMBED_AGENT_JAR");
    println!("cargo:rerun-if-changed=../../java/rewind-agent/build/libs/rewind-agent-all.jar");

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let generated = out_dir.join("embedded_agent_jar.rs");

    if let Some(jar_path) = resolve_agent_jar(&manifest_dir) {
        let out_jar = out_dir.join("rewind-agent-all.jar");
        fs::copy(&jar_path, &out_jar).unwrap_or_else(|err| {
            panic!(
                "failed to copy embedded agent jar from {} to {}: {err}",
                jar_path.display(),
                out_jar.display()
            )
        });
        fs::write(
            &generated,
            "pub const EMBEDDED_AGENT_JAR: &[u8] = include_bytes!(concat!(env!(\"OUT_DIR\"), \"/rewind-agent-all.jar\"));\n",
        )
        .expect("failed to write embedded_agent_jar.rs");
    } else {
        fs::write(&generated, "pub const EMBEDDED_AGENT_JAR: &[u8] = &[];\n")
            .expect("failed to write empty embedded_agent_jar.rs");
    }
}
