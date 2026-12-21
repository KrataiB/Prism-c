//! Adds the Swift runtime library search path on macOS hosts.
//!
//! `apple-cf`'s Swift bridges auto-link `swiftCompatibility*`, and the linker
//! looks for them under a full-Xcode toolchain path. Command Line Tools-only
//! machines keep them elsewhere, so ask `xcrun` where `swiftc` is and add its
//! sibling `lib/swift/macosx` directory.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    #[cfg(target_os = "macos")]
    {
        let Ok(out) = std::process::Command::new("xcrun")
            .args(["--find", "swiftc"])
            .output()
        else {
            return;
        };
        let swiftc = String::from_utf8_lossy(&out.stdout);
        let Some(toolchain_usr) = std::path::Path::new(swiftc.trim()).ancestors().nth(2) else {
            return;
        };
        let dir = toolchain_usr.join("lib/swift/macosx");
        if dir.is_dir() {
            println!("cargo:rustc-link-search=native={}", dir.display());
        }
    }
}
