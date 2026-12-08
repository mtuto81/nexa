use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=win32_runtime.rs");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR is set by Cargo"));
    let runtime_lib = out_dir.join("nexa_runtime.lib");
    let rustc = env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let target = env::var("TARGET").expect("TARGET is set by Cargo");
    let status = Command::new(rustc)
        .args(["--crate-type", "staticlib", "--edition", "2021", "--target", &target])
        .arg("win32_runtime.rs")
        .arg("-o")
        .arg(&runtime_lib)
        .status()
        .expect("could not start rustc to build the Windows runtime");
    if !status.success() {
        panic!("failed to build win32_runtime.rs as a static library");
    }
}
