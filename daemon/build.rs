// SPDX-License-Identifier: GPL-2.0-or-later
//! The holder's build id (design `docs/reports/serio-cec-design.md` Decision 4): a 64-bit
//! FNV-1a hash of the holder's source files, each with its name and length, exported to the
//! crate as `HOLDER_BUILD_ID` (16 lowercase hex digits). `holder.rs` sends it in its hello reply
//! and `status` prints it, so that the installer restarts the holder only when its sources
//! changed. No external crate (AGENTS.md rule 7).

use std::env;
use std::fs;
use std::path::PathBuf;

/// What `hold` is built from, relative to this crate: the command line that dispatches to it,
/// every module it reaches, and the manifests (the workspace's holds the release profile). A
/// change in any of them changes the id.
const HOLDER_SOURCES: [&str; 10] = [
    "src/main.rs",
    "src/holder.rs",
    "src/holder_proto.rs",
    "src/pulse8.rs",
    "src/sys.rs",
    "src/host.rs",
    "src/exit.rs",
    "../shared/host.rs",
    "Cargo.toml",
    "../Cargo.toml",
];

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

fn main() {
    let here = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let mut h = FNV_OFFSET;
    for name in HOLDER_SOURCES {
        let path = here.join(name);
        println!("cargo:rerun-if-changed={}", path.display());
        let src = fs::read(&path).unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
        let len = (src.len() as u64).to_le_bytes();
        for b in name.bytes().chain(len).chain(src) {
            h = (h ^ u64::from(b)).wrapping_mul(FNV_PRIME);
        }
    }
    println!("cargo:rustc-env=HOLDER_BUILD_ID={h:016x}");
}
