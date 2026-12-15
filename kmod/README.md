# Kernel module

`nvidia-dp-cec.ko`: registers `/dev/cecN` adapters with the kernel CEC framework for DisplayPort CEC-Tunneling-over-AUX adapters on NVIDIA GPUs. One module, written in Rust plus a thin C shim, `Dual MIT/GPL` (D18). Tasks: `docs/planning/implementation-tracker.md`, section "M5".

| File | Contents |
|---|---|
| `nvidia_dp_cec.rs` | Rust crate root (`module!`): backend choice, the CEC adapter callbacks |
| `rm_backend.rs` | In-kernel RM backend: display discovery, the CEC callbacks' AUX I/O, the tunneling pump |
| `helper.rs` | Helper backend: the `/dev/nvidia-dp-cec` protocol (`include/uapi/`, v1) |
| `rm/` | In-kernel NVIDIA RM access through `nvidia_get_rm_ops()` (layouts per driver branch, events) |
| `logic/` | Pure Rust (`core` only), host-tested in `tests/kmod-logic`: AUX, tunneling registers, EDID, pump scheduling, helper protocol, discovery bookkeeping, GPU attach and waiting, the `backend` parameter and the `nvidia_branches` modinfo string |
| `shim.rs` | Rust declarations of the C shim (`shim.h`) and thin wrappers |
| `wq.rs` | The backends' workqueue and delayed work items |
| `shim.c`, `shim.h` | C shim: the CEC framework and the adapters' parent devices, DRM connector lookup, `symbol_get(nvidia_get_rm_ops)`, the control device's file operations, the `backend` parameter and the softdep. `shim.h` is the C ↔ Rust ABI |
| `Kbuild`, `Makefile` | Build |

The backend is the `backend` parameter, a string the installer sets once in modprobe.d (`options nvidia_dp_cec backend=rm|helper`, tracker D21); the module never switches at run time:
- `rm` (default): in-kernel RM. If the driver or kernel can't be used, the load fails with an error naming the cause and saying how to pick the backend again (SteamOS: re-run `packaging/steamos/install.sh`; Arch: run `nvidia-dp-cec-check`): proprietary taint `EPERM`; `nvidia_get_rm_ops` missing or not GPL-only `ENOENT`; driver branch not in `nvidia_branches`, or kernel CFI, `EOPNOTSUPP`.
- `helper`: only `/dev/nvidia-dp-cec`; RM is never touched.
- Anything else fails the load with `EINVAL`.

`modinfo` shows `parm: backend` (charp), `softdep: pre: nvidia nvidia-drm` and `nvidia_branches` (the RM backend's driver-branch allowlist, generated from `ALLOWED_BRANCHES` in `rm/abi.rs`; the installer reads it with `modinfo -F nvidia_branches`).

**In-kernel RM** (open driver 565+, an allowlisted branch, no proprietary taint, no kernel CFI): the module does the DP AUX I/O itself. RM lists a GPU only once nvidia-drm has opened it; until then (at boot) the module stays loaded, logs once that it waits, and checks again at every scan. It scans at load, on RM hotplug events and every 5 s: it sets up newly attached GPUs, finds CEC-capable DP displays, registers one adapter per display (named after its DRM connector, e.g. `NVIDIA DP-1`; a new display waits up to 10 s for nvidia-drm to show its EDID, tracker F33), and wakes on DisplayPort IRQ events, falling back to 20 ms polling if they don't arrive.

**Helper** (closed driver, older than 565, an unlisted branch, or kernel CFI): the module exposes `/dev/nvidia-dp-cec` and the helper in `src/` does the AUX I/O.

The kernel log says which backend is in use.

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
