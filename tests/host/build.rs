// SPDX-License-Identifier: GPL-2.0-or-later
//! Sets `HOLDER_BUILD_ID`, which `daemon/src/holder.rs` reads with `env!` (the daemon's
//! `daemon/build.rs` sets the real id). The host tests pass build ids explicitly, so a fixed value
//! does.

fn main() {
    println!("cargo:rustc-env=HOLDER_BUILD_ID=0000000000000000");
}
