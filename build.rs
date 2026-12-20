#![allow(clippy::disallowed_methods, reason = "build scripts are exempt")]

fn main() {
    // Without an explicit rerun-if-changed, cargo reruns this script (and so
    // recompiles the crate) whenever any file in the package changes,
    // including tests and docs.
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rustc-check-cfg=cfg(gles)");

    // `gpui_dynamic_std`: `std` is linked as a shared library
    // (`-C prefer-dynamic`, which `.cargo/config.toml` sets). Code inside that
    // library allocates with its own default allocator, never with a
    // `#[global_allocator]` of the executable, so the DLL boundary tests,
    // whose tagged allocators assume each binary owns its heap, abort there
    // (`tests/dll_boundary.rs`). They are compiled out with it.
    println!("cargo::rustc-check-cfg=cfg(gpui_dynamic_std)");
    if dynamic_std() {
        println!("cargo::rustc-cfg=gpui_dynamic_std");
    }
}

/// Whether the last `prefer-dynamic` codegen flag in this build turns it on.
fn dynamic_std() -> bool {
    let flags = std::env::var("CARGO_ENCODED_RUSTFLAGS").unwrap_or_default();
    let mut dynamic = false;
    let mut codegen_next = false;
    for flag in flags.split('\x1f') {
        let option = if codegen_next {
            codegen_next = false;
            flag
        } else if flag == "-C" || flag == "--codegen" {
            codegen_next = true;
            continue;
        } else if let Some(option) = flag.strip_prefix("-C") {
            option
        } else {
            continue;
        };
        match option.strip_prefix("prefer-dynamic") {
            Some("") => dynamic = true,
            Some(value) => {
                let value = value.trim_start_matches('=');
                dynamic = matches!(value, "y" | "yes" | "on" | "true");
            }
            None => {}
        }
    }
    dynamic
}
