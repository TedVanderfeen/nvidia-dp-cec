# Kernel module

`nvidia-dp-cec.ko`: registers `/dev/cecN` adapters with the kernel CEC framework for DisplayPort CEC-Tunneling-over-AUX adapters on NVIDIA GPUs. One module, written in Rust plus a thin C shim, `Dual MIT/GPL` (D18). Tasks: `docs/planning/implementation-tracker.md`, section "M5".

| File | Contents |
|---|---|
| `nvidia_dp_cec.rs` | Rust crate root (`module!`): backend choice, the CEC adapter callbacks |
| `rm_backend.rs` | In-kernel RM backend: display discovery, the CEC callbacks' AUX I/O, the tunneling pump |
| `helper.rs` | Helper backend: the `/dev/nvidia-dp-cec` protocol (`include/uapi/`, v1) |
| `rm/` | In-kernel NVIDIA RM access through `nvidia_get_rm_ops()` (layouts per driver branch, events) |
| `logic/` | Pure Rust (`core` only), host-tested in `tests/kmod-logic`: AUX, tunneling registers, EDID, pump scheduling, helper protocol, discovery bookkeeping |
| `shim.rs` | Rust declarations of the C shim (`shim.h`) and thin wrappers |
| `wq.rs` | The backends' workqueue and delayed work items |
| `shim.c`, `shim.h` | C shim: the CEC framework and the adapters' parent devices, DRM connector lookup, `symbol_get(nvidia_get_rm_ops)`, the control device's file operations, the `backend` parameter. `shim.h` is the C ↔ Rust ABI |
| `Kbuild`, `Makefile` | Build |

Backends, chosen at load time with the `backend` parameter:
- `0` (default): in-kernel RM if usable, else the helper.
- `1`: in-kernel RM only; the load fails if RM is unusable.
- `2`: helper only.

**In-kernel RM** (open driver 565+, an allowlisted branch, no proprietary taint, no kernel CFI): the module does the DP AUX I/O itself. It finds CEC-capable DP displays at load, on RM hotplug events and every 5 s, registers one adapter per display (named after its DRM connector, e.g. `NVIDIA DP-1`; a new display waits up to 10 s for nvidia-drm to show its EDID, tracker F33), and wakes on DisplayPort IRQ events, falling back to 20 ms polling if they don't arrive.

**Helper** (closed driver, or older than 565): the module exposes `/dev/nvidia-dp-cec` and the helper in `src/` does the AUX I/O.

The kernel log says which backend is in use and why.

Each adapter's sysfs parent is an auxiliary device `nvidia_dp_cec.cec.N` under the GPU, so an open `/dev/cecN` keeps this module loaded (tracker F21).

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
- `make -C kmod clean` removes the build output.

The pure logic in `logic/` is tested on the host: `make test-rust` (part of `make test` when cargo is installed).
