//! Tauri 2 build script generating context, capability, and resource metadata.

fn main() {
    println!("cargo:rerun-if-env-changed=VOICE_AGENT_MODEL_MIRROR_URL");
    tauri_build::build();
}
