//! Compiles the macOS Objective-C Sparkle 2 runtime bridge on macOS targets.
//!
//! Links Apple SDK frameworks only (`Foundation`, `CoreFoundation`, `AppKit`, `Security`): no
//! Sparkle headers, embedded framework bundle, or link-time Sparkle library is
//! required for Cargo builds. On macOS, `objc/sparkle_bridge.m` validates and
//! dynamically loads `Contents/Frameworks/Sparkle.framework` via `NSBundle` at
//! runtime.

fn main() {
    println!("cargo:rerun-if-changed=objc/sparkle_bridge.m");
    compile_macos_bridge();
}

#[cfg(target_os = "macos")]
fn compile_macos_bridge() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    cc::Build::new()
        .file("objc/sparkle_bridge.m")
        .flag("-fobjc-arc")
        .compile("voice_agent_sparkle_bridge");
    println!("cargo:rustc-link-lib=framework=Foundation");
    println!("cargo:rustc-link-lib=framework=CoreFoundation");
    println!("cargo:rustc-link-lib=framework=AppKit");
    println!("cargo:rustc-link-lib=framework=Security");
}

#[cfg(not(target_os = "macos"))]
fn compile_macos_bridge() {}
