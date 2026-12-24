//! Runs the demo directly on the machine's native backend (`cargo run`).
//!
//! `nsh run` goes through the host nsh generates and uses `#[native_components]`
//! in `lib.rs` instead of this file.

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
fn main() -> impl std::process::Termination {
    nsh_erika_demo_common::run_native::<nsh_app_erika_demo_handle::App>(
        "demo_handle",
        "com.example.demo_handle",
    )
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
compile_error!(
    "Run this binary on macOS, Windows or Linux; use the TSX entry with nsh run for iOS and Android."
);
