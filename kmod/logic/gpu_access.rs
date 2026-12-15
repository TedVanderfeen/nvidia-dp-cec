// SPDX-License-Identifier: GPL-2.0 OR MIT

//! The `gpu_access` module parameter and the `nvidia_branches` modinfo field (tracker D21,
//! Decision 6).
//!
//! The installer picks the GPU access path once and writes it to modprobe.d
//! (`gpu_access=kernel` or `gpu_access=userspace`); the module never switches at run time, and
//! loads with `kernel` when nothing is set. To decide, the installer reads kernel GPU access's
//! driver-branch allowlist from the built module (`modinfo -F nvidia_branches`), which
//! [`modinfo_entry`] formats at compile time from the module's one list
//! (`rm::abi::ALLOWED_BRANCHES`).

/// Value of the `gpu_access` module parameter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GpuAccess {
    /// `kernel` (the default): the module calls NVIDIA's in-kernel RM itself; the load fails if
    /// the driver or kernel can't be used.
    Kernel,
    /// `userspace`: `/dev/nvidia-dp-cec` for the userspace helper; RM is never touched.
    Userspace,
}

impl GpuAccess {
    /// Exactly `kernel` or `userspace`; `None` for anything else (no alias for the old
    /// `backend` values).
    pub(crate) fn parse(value: &[u8]) -> Option<Self> {
        match value {
            b"kernel" => Some(GpuAccess::Kernel),
            b"userspace" => Some(GpuAccess::Userspace),
            _ => None,
        }
    }
}

/// Decimal digits of `v`.
const fn digits(mut v: u32) -> usize {
    let mut n = 1;
    while v >= 10 {
        v /= 10;
        n += 1;
    }
    n
}

/// Length of the `.modinfo` string `key=v1,v2,…` for `values`, NUL included.
pub(crate) const fn modinfo_len(key: &[u8], values: &[u32]) -> usize {
    let mut len = key.len() + 1 + 1;
    let mut i = 0;
    while i < values.len() {
        if i > 0 {
            len += 1;
        }
        len += digits(values[i]);
        i += 1;
    }
    len
}

/// A loadable module's `.modinfo` string `key=v1,v2,…\0`, as `MODULE_INFO(key, "v1,v2,…")`
/// emits it. `N` must be [`modinfo_len`]`(key, values)`; in a `static` initialiser a mismatch
/// fails the build.
pub(crate) const fn modinfo_entry<const N: usize>(key: &[u8], values: &[u32]) -> [u8; N] {
    assert!(N == modinfo_len(key, values));
    let mut out = [0u8; N];
    let mut pos = 0;
    while pos < key.len() {
        out[pos] = key[pos];
        pos += 1;
    }
    out[pos] = b'=';
    pos += 1;
    let mut i = 0;
    while i < values.len() {
        if i > 0 {
            out[pos] = b',';
            pos += 1;
        }
        let mut v = values[i];
        let n = digits(v);
        let mut d = n;
        while d > 0 {
            d -= 1;
            out[pos + d] = b'0' + (v % 10) as u8;
            v /= 10;
        }
        pos += n;
        i += 1;
    }
    out
}
