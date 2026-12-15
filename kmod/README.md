# Kernel module

`nvidia-dp-cec.ko`: registers `/dev/cecN` adapters with the kernel CEC framework for DisplayPort CEC-Tunneling-over-AUX adapters on NVIDIA GPUs. One module, written in Rust plus a thin C shim, `Dual MIT/GPL` (D18). Tasks: `docs/planning/implementation-tracker.md`, section "M5".

| File | Contents |
|---|---|
| `nvidia_dp_cec.rs` | Rust crate root (`module!`); `logic/` (pure Rust, host-tested) and `rm/` (in-kernel NVIDIA RM access) are its submodules |
| `shim.c`, `shim.h` | C shim: the CEC framework, DRM connector lookup, `symbol_get(nvidia_get_rm_ops)`, the control device's file operations, the `backend` parameter. `shim.h` is the C ↔ Rust ABI |
| `Kbuild`, `Makefile` | Build |

Backends, chosen at load time with the `backend` parameter (`0` auto, `1` in-kernel RM only, `2` helper only):
- **In-kernel RM** (open driver 565+): the module does the DP AUX I/O itself through `nvidia_get_rm_ops()`.
- **Helper** (closed driver, or older than 565): the module exposes `/dev/nvidia-dp-cec` (`include/uapi/`, v1) and the helper in `src/` does the AUX I/O.

## Building

Needs the target kernel's headers with `CONFIG_RUST=y` and the Rust metadata (`rust/*.rmeta`), kernel 6.17 or newer.

```sh
make -C kmod [KDIR=/lib/modules/<release>/build] [W=1]
```

- `KDIR` defaults to the running kernel.
- Rust code only builds with the exact rustc build that built the kernel (`CONFIG_RUSTC_VERSION_TEXT`, tracker F18). `tools/kernel-rustc.sh KDIR` finds it:
  - the system `rustc` if it reports exactly that version;
  - for kernels built with Arch Linux's rust package (Arch, CachyOS, SteamOS), it downloads that package, plus the `llvm-libs` it was built against if the system LLVM differs, from archive.archlinux.org into `${XDG_CACHE_HOME:-~/.cache}/nvidia-dp-cec/toolchains/`, without installing anything, and uses a wrapper there;
  - otherwise it fails; install the matching rustc and pass `RUSTC=/path/to/rustc`.
- Clang-built kernels (`CONFIG_CC_IS_CLANG=y`) are built with `LLVM=1` automatically.
