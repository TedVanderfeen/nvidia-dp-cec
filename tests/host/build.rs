// SPDX-License-Identifier: MIT
//! Compiles `uapi_offsets.c` against `include/uapi/nvidia-dp-cec.h` with the host C compiler
//! (`$CC`, default `cc`), runs it and leaves its output in `$OUT_DIR/uapi_offsets.txt` for
//! `test_uapi.rs`, which compares it with `shared/uapi.rs`.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    let here = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let include = here.join("../../include/uapi");
    let src = here.join("uapi_offsets.c");
    println!("cargo:rerun-if-changed={}", src.display());
    println!("cargo:rerun-if-changed={}", include.join("nvidia-dp-cec.h").display());
    println!("cargo:rerun-if-env-changed=CC");
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let exe = out.join("uapi_offsets");
    let cc = env::var_os("CC").unwrap_or_else(|| OsString::from("cc"));
    let status = Command::new(&cc)
        .args(["-std=c11", "-Wall", "-Wextra", "-Werror", "-I"])
        .arg(&include)
        .arg("-o")
        .arg(&exe)
        .arg(&src)
        .status()
        .unwrap_or_else(|e| panic!("running the C compiler {cc:?}: {e} (set CC)"));
    assert!(status.success(), "compiling tests/host/uapi_offsets.c against include/uapi/nvidia-dp-cec.h failed");
    let run = Command::new(&exe).output().unwrap_or_else(|e| panic!("running {}: {e}", exe.display()));
    assert!(run.status.success(), "{} failed", exe.display());
    fs::write(out.join("uapi_offsets.txt"), run.stdout).expect("writing uapi_offsets.txt");
}
