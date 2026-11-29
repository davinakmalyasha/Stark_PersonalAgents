//! Linker inputs for the bundled speech engine.
//!
//! Vulkan builds need the SDK's library directory on the final server link.
//! GNU builds also need the GNU C++ runtime for the C++ engine; Rust does not
//! add it for a static C++ archive.

use std::env;
use std::path::Path;

fn main() {
    println!("cargo:rerun-if-env-changed=VULKAN_SDK");
    println!("cargo:rerun-if-changed=build.rs");

    if env::var_os("CARGO_FEATURE_STT_VULKAN").is_some()
        && let Some(sdk) = env::var_os("VULKAN_SDK")
    {
        // ggml emits `cargo:rustc-link-lib=vulkan-1`; the SDK's Lib directory
        // is not on rustc's search path automatically. MSVC uses Lib, Unix
        // SDKs use lib.
        for directory in ["Lib", "lib"] {
            let path = Path::new(&sdk).join(directory);
            if path.is_dir() {
                println!("cargo:rustc-link-search=native={}", path.display());
            }
        }
    }

    if env::var_os("CARGO_FEATURE_STT").is_none() {
        return;
    }
    if env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default() != "gnu" {
        return;
    }

    // The C++ side uses the GNU C++ runtime (libstdc++/libgcc). The link-arg
    // places it after the archive group so GNU ld resolves the C++ symbols.
    println!("cargo:rustc-link-lib=dylib=stdc++");
    println!("cargo:rustc-link-arg=-lstdc++");
}
